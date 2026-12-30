# 更新记录 / Changelog

## 0.3.0

**行为变化**

- 新工作区或热基线里的缓存全部来自同一个来源，不再把上一代热基线的缓存拼进新的一代，也不再改动源码文件的修改时间。
- 移除工作区时，它缺少热基线带着的某项仍然有效的缓存，或其中一项更差（热基线的与锁文件一致而它的不一致，或者一致的项没有增多而它的更旧），就保留现有的热基线，它其余较新的缓存也不移交。
- `git cow remove --warm` 遇到上面的情况会报错并保留工作区，不再接着带上旧缓存并照常移除。依赖它的脚本请改用不带 `--warm` 的移除，或先执行 `baseline refresh --from <路径>`。
- `baseline refresh` 不再把较新的缓存换成某个工作区里较旧的；没有更合适的工作区时，用当前的热基线自己跟上默认分支，缓存不变；已是最新时不重建。
- `baseline refresh --from` 以指定的工作区为准，热基线的缓存可能变少或变旧，会明确列出。
- 选择缓存来源时：空目录不算缓存；与目标的锁文件一致的优先，即使它刚刚变化过、源码差异更多，或带着的缓存较少；其次比较完好的缓存项数，正在变化的排在完好的之后；其他条件相同时用缓存较新的，不再总是优先用热基线；工作区超过 8 个时，后面的也参与比较。
- `node_modules`、`target`、`.venv` 有对应的锁文件时，对不上或说不准的一律不带入新工作区，也不进入热基线，由你重新安装；不再带入不一致的旧依赖。因此切换到依赖不同的提交、或锁文件刚更新时，新工作区可能需要完整安装。
- 没有装完、装完之后又被增减过包的 `node_modules` 不再带入。bun 与 yarn 2 以上无从确认有没有装完，它们的 `node_modules` 不再带入。
- 下面这些内容锁文件说明不了，与目标提交不一致或无从确认时，不再带入所在的 `node_modules` 或 `.venv`：从本地目录复制安装的包、按 `*.patch` 改写过的依赖、按 schema 生成的 Prisma 客户端。
- 不再带入 `.next` 里的正式构建结果，其余缓存照常带入。执行 `next start` 之前先构建，与刚检出的工作区相同。
- 移除工作区不再为正在读取它的命令等待最多 3 秒。
- `baseline status` 列出各个来源缺少哪些缓存、哪些更旧或与锁文件不一致，以及处理办法。

**升级影响**

- 不需要手工操作，配置项没有变化。
- 旧版本建立的热基线可能混有不同来源的缓存，不再使用，下次更新时重建；升级后第一次新建工作区可能需要重新安装依赖。旧的热基线与 `.git/cowwt/leaving/` 会自动清理。

**修复**

- 新建工作区或更新热基线途中，来源改了源码并完成构建时，不再得到旧源码配新产物、构建工具却认为已是最新的结果。
- 重新构建过 `.next` 之类产物、但依赖较旧的工作区移除后，热基线里已升级的依赖不再退回旧版本；在较旧的提交上执行过 `npm ci` 的也一样。
- 更新热基线期间新建工作区，照常从现有的热基线带上缓存，不再改用别的来源；新建正在读取热基线时，移除工作区照常移交缓存。
- 来源在新建途中被移除，或其中的缓存正在被改写时，换用另一个带着这些缓存的来源。
- 锁文件打不开不再被当成有别的命令占用着。
- 比较各个来源时，也算上深层子目录里的缓存。
- 换了锁文件却没有重新安装依赖的工作区，运行过 vite 之类会写入 `node_modules` 的工具之后被移除，热基线里已升级的依赖不再退回旧版本。
- 使用稀疏索引并配置了过滤器（例如 LFS）的仓库，新工作区照常带入依赖。
- 安装或升级依赖途中被终止，或者手动删掉了几个包的工作区，不再把残缺的依赖带进新工作区或热基线。
- 装完依赖之后立刻切换到锁文件不同的分支，新工作区不再得到另一个分支的依赖。
- 部分克隆的仓库里移除工作区时，不再联网下载；远端不响应时也不再一直等待。
- 登记锁或仓库名册一直被别的进程占着时，命令不再重复等待或无限等待。
- 缓存里指到工作区外面的相对链接（例如 pnpm 的全局虚拟存储），在目录深度不同的新工作区里不再断开。
- 一次安装建立的几个 `node_modules` 不再只带入其中一部分，子包不会静默换成另一个版本。
- `.env` 之类的单个文件是指到工作区外面的相对链接时，在目录深度不同的新工作区里不再断开。
- 新工作区里的 Rust 程序不再加载源工作区的动态库（macOS），也不再使用过程宏写进程序的源工作区路径；这样的单元会重新编译。
- 构建脚本把文件生成在源码目录里、又被忽略时，新工作区会重新生成它们，不再编译失败。
- 经过链接或以不同的大小写建立的 Python 虚拟环境，在新工作区激活后不再指向源工作区；scikit-build-core 的可编辑安装不再导入源工作区的代码，meson-python 的不再带入。
- TypeScript 的增量记录放在 `node_modules` 里时，`tsc` 在新工作区里不再只报告成功却不生成文件。

**Behavior changes**

- All caches in a new worktree or in the warm baseline now come from one source. Caches of the previous baseline are no longer mixed into a new one, and modification times of source files are no longer changed.
- When a worktree being removed lacks a cache of the warm baseline that is still valid, or has a worse one (the baseline's matches the lock files and its own does not, or no more of them match than before and its own is older), the current baseline is kept and the worktree's other, newer caches are not handed over either.
- In that situation `git cow remove --warm` reports an error and keeps the worktree, instead of carrying the old caches over and removing it. Scripts that rely on it should remove without `--warm`, or run `baseline refresh --from <path>` first.
- `baseline refresh` no longer replaces newer caches with older ones from some worktree. If no worktree is a better choice, the current baseline itself catches up with the default branch and keeps its caches; if it is up to date, nothing is rebuilt.
- `baseline refresh --from` goes by the worktree you name. The baseline may lose caches or get older ones, and these are listed.
- When picking a source for caches: empty directories no longer count; caches that match the target's lock files come first, even if they changed a moment ago, the source files differ more or the source has fewer caches; next comes the number of intact caches, with caches that are changing ranking after intact ones; if everything else is equal, the source with newer caches wins rather than always the warm baseline; with more than 8 worktrees, the later ones are compared too.
- When `node_modules`, `target` or `.venv` has a lock file, a cache that does not match it, or cannot be shown to, is no longer brought into a new worktree or the warm baseline; you install again instead of getting outdated dependencies. After switching to a commit with other dependencies, or right after the lock file was updated, a new worktree may therefore need a full install.
- A `node_modules` that was not fully installed, or had packages added or removed afterwards, is no longer brought along. With bun and Yarn 2 or later there is no way to confirm that an install finished, so their `node_modules` is no longer brought along.
- The lock file says nothing about packages copied from a local directory, dependencies rewritten by `*.patch` files, and Prisma clients generated from a schema. When these do not match the target commit, or cannot be shown to, the `node_modules` or `.venv` that holds them is no longer brought along.
- The production build in `.next` is no longer brought along; the other caches in it still are. Build before running `next start`, as in any fresh checkout.
- Removing a worktree no longer waits up to 3 seconds for commands that are reading it.
- `baseline status` lists which caches each source lacks, which are older or do not match the lock files, and what to do about it.

**Upgrading**

- Nothing needs to be done by hand, and no setting has changed.
- Warm baselines built by older versions may mix caches from different sources. They are no longer used and are rebuilt at the next update, so the first worktree you create after upgrading may need its dependencies installed again. Old baselines and `.git/cowwt/leaving/` are cleaned up automatically.

**Fixes**

- When the source is edited and built while a worktree is being created or the warm baseline is being updated, the result no longer combines old source files with new build output that build tools take for up to date.
- Removing a worktree that rebuilt something like `.next` but has older dependencies no longer takes upgraded dependencies in the warm baseline back to the old version; the same goes for a worktree where `npm ci` was run on an older commit.
- Worktrees created while the warm baseline is being updated take their caches from the current baseline as usual instead of from another source, and removing a worktree hands its caches over even while the baseline is being read.
- When the source is removed while a worktree is being created, or its caches are being rewritten, another source that has them is used.
- A lock file that cannot be opened is no longer taken for one held by another command.
- Caches in deeply nested directories now count when sources are compared.
- Removing a worktree whose lock file changed without reinstalling, and where a tool that writes into `node_modules` such as vite was run afterwards, no longer takes upgraded dependencies in the warm baseline back to the old version.
- In repositories with a sparse index and a filter such as LFS, new worktrees get their dependencies as usual.
- When installing or upgrading dependencies was interrupted, or a few packages were deleted by hand, the incomplete dependencies no longer end up in new worktrees or the warm baseline.
- When you switch to a branch with another lock file right after installing, new worktrees no longer get the dependencies of the other branch.
- Removing a worktree of a partial clone no longer downloads anything, and no longer waits forever when the remote does not answer.
- When another process never releases the registration lock or the list of repositories, commands no longer wait for it repeatedly or forever.
- Relative links in caches that leave the worktree, such as those into the global virtual store of pnpm, no longer break in a new worktree at another directory depth.
- The several `node_modules` directories of one install are no longer brought along only in part, so packages of a workspace no longer silently resolve to another version.
- A single file such as `.env` that is a relative link leading out of the worktree no longer breaks in a new worktree at another directory depth.
- Rust programs in a new worktree no longer load dynamic libraries of the source worktree (macOS), nor use paths of the source worktree that a procedural macro wrote into them; such units are recompiled.
- When a build script generates files next to the source code and they are ignored, a new worktree generates them again instead of failing to compile.
- A Python virtual environment created through a link or typed in another case no longer points to the source worktree when activated in a new one. Editable installs by scikit-build-core no longer import code of the source worktree, and environments with editable installs by meson-python are left out.
- When the incremental records of TypeScript are kept in `node_modules`, `tsc` in a new worktree no longer reports success without writing any files.

## 0.2.0

**行为变化**

- `.env` 等单个文件改为取自主工作区，不再取自缓存最多的工作区。设置 `[copy_ignored] local_from = "current"` 可改为取自执行命令时所在的工作区。
- 新工作区的内容先在旁边的私有目录里全部备好，再一次装入目标。装入之前目标目录里只有 `.git`；有自定义检出过滤器时，排在前面的文件会提前出现。
- 创建失败或中断时，如果目标目录里有任何文件，或有人已在其中暂存、提交、改过工作区配置，会保留目录、登记与索引并说明原因，不再删除。
- 创建失败或中断后，分支与原生 git 一样保留，不再删除或改回。重试时改用 `git worktree add <路径> <分支>`，或先删除该分支。
- 开始装入之后才收到中断时，会装完并保留工作区，跳过 hook，以 130 退出。
- 创建期间工作区被移走、换成别的工作区，或检出的提交变了时，停止写入并以非零退出，不执行 hook。
- 目标里已有同名文件时保留它并提示，不再用检出的版本覆盖。
- 有操作正在仓库中运行，或有操作没能收尾时，`cowwt uninstall` 不清理该仓库，并以 1 退出。
- `compact` 的退出码：0 正常（包括有文件被跳过），1 出错，3 有文件出现两个版本，另一个版本可用 `cowwt recover` 取回。
- macOS 上有用 `sudo` 启动的进程，或其他登录用户的进程在运行时，`compact` 无法确认它们是否打开着文件，会跳过可能受影响的文件并计入“使用中”，不另外提示，它们结束后的下一次运行会处理；确认它们不碰工作区、想立刻去重时，可设置环境变量 `COWWT_IGNORE_UNLISTED=1`。
- macOS 上 `compact` 把只读打开或只读映射着的文件也计入“使用中”并跳过；只为接收变更通知而打开的不算。
- 在不允许查询其他进程的沙箱里，macOS 上的 `compact` 把全部文件计入“使用中”并跳过，不再当作没有程序在用；确认没有别的程序在用时可设置 `COWWT_IGNORE_UNLISTED=1`。
- exFAT、FAT 等不支持“不覆盖改名”的卷上，新建工作区完全交给 git，不加速也不带入缓存。
- `.env` 或缓存带不进新工作区时（读不了、目标里已存在、在新工作区里没有被忽略、正在被别的程序改写）不再输出警告，原因只在 `COWWT_VERBOSE=1` 时输出；npm 包升级后副本更新不了时也一样。

**修复**

- 创建工作区期间源文件被修改时，不再出现内容错误而 `git status` 显示干净的情况。
- `compact` 不再覆盖处理期间保存的内容，并保留目标文件的扩展属性、ACL、权限与时间。
- 不再删除其他程序在创建期间放进目标目录的文件；回滚不再改动已被其他进程更新的分支，也不再注销其他工作区，包括在同一路径上重新创建的。
- 取消使用已有空目录的创建后，同一路径可以直接重试。
- 从工作区中运行原生 git 或 Cursor 触发 hook 时，`local_from = "current"` 能取到正确的来源。
- 源工作区暂存了未提交的 `.gitattributes`，或关闭了 `core.symlinks` 时，新工作区与原生 git 一致。
- 保留区里有目录读不到时，`cowwt recover restore` 不再丢失其中的内容。
- 修改换行设置或过滤器后创建的工作区，与原生 git 一致；`core.attributesFile` 写成相对路径时也一致。
- 创建期间移走新工作区，不再影响主工作区的未提交修改，也不再改动原路径上新建的其他工作区。
- 上次中断留下的内容或日志因权限或读取错误看不清时，不再被清理，并指出读不到的是哪个文件；修好权限后可以取回。
- `cowwt recover restore` 不知道文件原来的位置时直接报错，不再把文件放进当前目录。
- 创建期间在新工作区里提交、暂存或修改工作区配置，不再被覆盖或退回，不论发生得多早。
- 取消创建不再删除其他进程刚创建的同名分支。
- 创建期间改了 `.gitignore`，或忽略规则写成 `node_modules/*` 加例外时，不再带入没有被忽略的 `.env` 等文件，不论改动发生得多晚。
- 创建期间切换了提交时，post-checkout hook 不会收到过期的提交 ID。
- 新工作区的 `.git` 在创建期间被改成指向另一个工作区时，不再注销那个工作区。
- 依赖所在目录，或用任何方式读取其他文件的检出过滤器，结果与原生 git 一致。
- 中断操作的日志损坏或不完整时，不再清理暂存区，并说明它在哪里。
- `cowwt recover restore` 不再跟随链接把文件放到工作区之外；工作区的上级目录被换成链接时不放回，文件仍然保留。
- 强制终止后的提示指向真正没有创建完的工作区，不再建议 `git reset --hard`。
- macOS 上 `compact` 不再替换以其他用户身份运行的进程（例如 `sudo` 启动的）可能正打开着的文件，它们之后写入的内容不会丢失。
- 去重中断后收尾时，如果有 `sudo` 启动的进程在运行，不再把没有改动的文件报告为出现两个版本。
- 在 exFAT 等卷上新建工作区不再失败。
- macOS 上 `compact` 不再短暂换走已经被别的程序打开的文件；出现两个版本时的提示不再说留在原处的是较新的那个。
- macOS 上源文件正被别的程序经内存映射改写时，新工作区里不再出现内容不符却显示干净的文件。
- macOS 上源文件或缓存里有带“已锁定”标志的文件、文件夹或链接时，新建工作区不再失败并留下删不掉的目录，副本不带这个标志，新工作区和热基线的旧版本都能正常删除；带这个标志的 `.env` 等单个文件也能带入；收尾失败的提示指向真正留有内容的目录。
- macOS 上新工作区在另一个卷上时，带“已锁定”标志的 `.env` 等文件同样能带入，副本不带这个标志。
- 有读不了的目录时（已跟踪的或缓存里的），`compact` 只跳过并列出该目录，不再让整个工作区乃至全部工作区失败。
- 主工作区里有读不了的已跟踪目录时，新建工作区只把该目录交给 git 写出，其余文件照常克隆，`.env` 与缓存照常带入。
- macOS 上文件名在磁盘上的写法与 git 记录的不同时（重音字母等以分解形式存盘，或只改过大小写），这些文件新建时照常克隆，`compact` 照常共享，不再永远得不到共享。
- macOS 上换下来的副本只是被别的程序只读打开着，或以改不了文件的私有方式映射着时，`compact` 不再报告出现两个版本。
- 在不允许查询其他进程的沙箱里，不再收尾被强制终止的去重并把整批相同的副本放进保留区；回到不受限制的环境后照常收尾。
- macOS 上新建工作区与 `compact --fast` 查询其他进程改为多线程进行，为此花的时间不到原来的一半；这些线程与其他工作线程一样受 `jobs`、单进程上限与全机合计上限约束。
- 缓存目录在另一个卷上时，`compact` 把其中的文件计入“不支持”，不再逐个报错并以 1 退出。
- `~/.cowwt/run` 里的锁文件打不开时（主目录只读，或文件属于别的用户），`compact` 不再一直等待。
- 同时移除几个工作区，或 `baseline refresh` 正在运行时，移除不再排队等着更新热基线：这一次不移交缓存，照常删除。`git cow remove --warm` 照旧等待。热基线只是正被新建的工作区读取时，移除会等它读完（最多 3 秒）再移交。
- 缓存没能带进新的热基线时（来源里还有程序在写，或来源在途中被移除），保留现有的热基线，不再换成一份没有缓存的。自动移交不为此出声；`baseline refresh` 与 `git cow remove --warm` 说明原因并以非零退出。
- 移除工作区与新建同时进行时，新建不再空着手回去，也不为此等待。移交缓存期间那个工作区还完好，新建直接从它克隆；git 开始删除之后新建不再选它，移除被强制终止后也一样（之后用 `git worktree add -f` 在原处重建的是另一个工作区，不受影响）。新建正从某个工作区克隆缓存时，移除它的命令等克隆完（最多 3 秒）再删除。
- 重建热基线时，来源里没有而现有热基线里有的缓存会接着带上：各个工作区里都没有缓存时，`baseline refresh` 不再把热基线清空；被移除的工作区少了某项缓存时，也不再把那一项丢掉。在默认分支上已不被忽略的、所在目录已从默认分支删除的不带。带上旧缓存时，源码文件的修改时间会随之调整（改过的设为当前时间，没改过的不早于上一份热基线里的），cargo、make 这类按修改时间判断新旧的工具不会把旧产物当成最新的。要去掉某项缓存，先运行 `baseline clear`。
- 带着缓存的目录在要检出的提交里是符号链接或子模块时，只跳过这一份缓存。之前其余的缓存也一起带不进来，热基线也更新不了。
- `~/.cowwt/repos.lock` 打不开时，`baseline refresh` 与 `git cow remove --warm` 不再把已经更新好的热基线报成失败。
- 仓库里的 `.git/cowwt.lock` 打不开时，移除工作区不再每次都输出警告；确有没收尾的操作时才提示。
- 开发服务器正在改写 `node_modules/.cache`、`.next/cache` 这类临时目录时，新建工作区不带这些目录，其余缓存照常带入，不再整个放弃，耗时也与平时相同。
- 创建过程在占用新工作区索引的瞬间被强制终止时，不再留下空的 `index.lock`。
- 建立热基线期间主工作区的索引发生变化时，缓存不再被漏掉。
- 仓库里缺少某个对象时，需要换行或编码转换的文件不再与别的文件的内容相比较。
- 文件名以回车字符结尾的文件，按它自己的换行与过滤规则检出，与原生 git 一致。
- 设置了 `worktree.useRelativePaths` 时，取消创建能正常清理；`core.trustctime` 为假时，创建期间的改动能显示出来。

**新增**

- `cowwt recover`、`cowwt add --verify`、`cowwt compact --fast` 与 `--dry-run`、`cowwt doctor --verify-content`。
- 配置项 `verify`、`jobs`、`[copy_ignored] local_from`。
- `compact` 的处理器占用大幅降低，默认以后台优先级运行。

**Behavior changes**

- Single files such as `.env` now come from the main worktree instead of the worktree with the most caches. Set `[copy_ignored] local_from = "current"` to take them from the worktree you run the command in.
- A new worktree is now prepared completely in a private directory next to the target and then installed in one go. Until then the target contains only `.git`; with custom checkout filters, files that come before the filtered ones appear early.
- When creation fails or is interrupted and the target has any file, or someone has staged, committed or changed the worktree config in it, the directory, its registration and its index are kept and the reason is shown. They are no longer deleted.
- After a failed or interrupted creation the branch is kept, as with plain git; it is no longer deleted or moved back. To retry, use `git worktree add <path> <branch>`, or delete the branch first.
- If an interrupt arrives after installation has started, installation finishes and the worktree is kept; the hook is skipped and the exit code is 130.
- If the worktree is moved, replaced by another one or switched to another commit while it is being created, writing stops, the hook is not run and the exit code is not zero.
- Files that already exist in the target at the path of a tracked file are kept and reported instead of being overwritten by the checkout.
- `cowwt uninstall` leaves a repository alone and exits with 1 while an operation is running in it or could not be finished.
- `compact` exit codes: 0 for success (including skipped files), 1 for an error, 3 when a file ended up with two versions; get the other one back with `cowwt recover`.

**Fixes**

- Changing a source file while a worktree is being created no longer leads to wrong content that `git status` reports as clean.
- `compact` no longer overwrites content saved while it runs, and it keeps the target's extended attributes, ACLs, permissions and times.
- Files that other programs put in the target directory during creation are no longer deleted. Rolling back no longer touches a branch that another process has updated, or unregisters other worktrees, including one created again at the same path.
- After cancelling a creation that used an existing empty directory, the same path can be used again right away.
- `local_from = "current"` finds the right source when plain git run inside a worktree, or Cursor, triggers the hook.
- Worktrees match plain git when the source has a staged but uncommitted `.gitattributes`, or when `core.symlinks` is off.
- `cowwt recover restore` no longer loses the content of a directory it cannot read.
- On macOS, a locked `.env` is also brought along when the new worktree is on another volume, and the copy is not locked.
- When the main worktree has a tracked directory that cannot be read, only that directory is left to git; the other files are still cloned, and `.env` and caches are still brought along.
- On macOS, files whose names are spelled differently on disk than in git (accented letters stored in decomposed form, or a change of case only) are cloned and shared like any other file.
- On macOS, `compact` no longer reports two versions when the replaced copy is only mapped privately by another program, which cannot change the file.
- `compact` no longer waits forever when the lock files in `~/.cowwt/run` cannot be opened, because the home directory is read-only or the files belong to another user.
- Removing several worktrees at once, or removing one while `baseline refresh` is running, no longer queues up to update the warm baseline: that removal skips the hand-over and deletes as usual. `git cow remove --warm` still waits. When the warm baseline is only being read by worktrees under creation, the removal waits for them (3 seconds at most) and then hands over.
- When a cache cannot be brought into the new warm baseline (a program is still writing to the source, or the source is removed on the way), the current warm baseline is kept instead of being replaced by one without that cache. The automatic hand-over stays quiet about it; `baseline refresh` and `git cow remove --warm` say why and exit non-zero.
- Creating a worktree while another is being removed no longer ends up without caches, and does not wait for the removal. While the caches are handed over the worktree is still intact, so creation clones straight from it; once git starts deleting it, creation no longer picks it, and neither after a removal that was killed (a worktree created again in the same place with `git worktree add -f` is a different one and is not affected). When a creation is cloning caches from a worktree, the command removing it waits for the clone (3 seconds at most) before deleting.
- Rebuilding the warm baseline now carries over caches the source does not have but the current baseline does: `baseline refresh` no longer empties the baseline when no worktree has caches, and removing a worktree that lacks one of the caches no longer drops it. Caches that are no longer ignored on the default branch, or whose directory was deleted from it, are left out. When older caches are carried over, the modification times of source files are adjusted to match (changed files get the current time, unchanged ones are never older than in the previous baseline), so tools that compare modification times (cargo, make) do not take the older build output for up to date. To drop a cache, run `baseline clear` first.
- When a directory that holds a cache is a symlink or a submodule in the commit being checked out, only that cache is skipped. Before, no cache was brought along at all and the warm baseline could not be updated.
- `baseline refresh` and `git cow remove --warm` no longer report a warm baseline that was updated as a failure when `~/.cowwt/repos.lock` cannot be opened.
- Removing a worktree no longer prints a warning every time when `.git/cowwt.lock` in the repository cannot be opened; it only does when an operation was left unfinished.
- Caches and `.env` that cannot be brought along no longer print a warning; the reason is shown with `COWWT_VERBOSE=1`. The same goes for a copy that cannot be updated after an npm upgrade.
- While a development server rewrites temporary directories such as `node_modules/.cache` or `.next/cache`, new worktrees get the rest of the cache instead of none of it, and take no longer than usual.
- On macOS, the threads that look at other processes obey `jobs`, the per-process limit and the machine-wide limit like all other worker threads.
- Worktrees created after changing line-ending settings or filters match plain git, also when `core.attributesFile` is a relative path.
- Moving a new worktree away while it is being created no longer affects uncommitted changes in the main worktree, or another worktree created at the same path.
- Files left by an interrupted operation are no longer cleaned up when they or its journal cannot be read because of permissions or I/O errors, and the unreadable file is named; fix the permissions to get them back.
- `cowwt recover restore` reports an error when it does not know where files belong, instead of putting them in the current directory.
- Commits, staged content and worktree config changes made in a new worktree during creation are no longer overwritten or moved back, however early they happen.
- Cancelling a creation no longer deletes a branch of the same name that another process has just created.
- `.env` and other files that are not ignored are no longer brought along when `.gitignore` changes during creation, however late, or when the rules are written as `node_modules/*` with exceptions.
- The post-checkout hook no longer receives an outdated commit ID when another commit is checked out during creation.
- If the `.git` of a new worktree is changed to point to another worktree during creation, that other worktree is no longer unregistered.
- Checkout filters that depend on the directory they run in, or read other files in any way, give the same result as plain git.
- When the journal of an interrupted operation is damaged or incomplete, its staging area is no longer cleaned up, and its location is reported.
- `cowwt recover restore` no longer follows links and puts files outside the worktree. If a directory above the worktree has been replaced by a link, nothing is restored and the files are kept.
- The message after a forced termination names the worktree that is really incomplete, and no longer suggests `git reset --hard`.
- Cancelling a creation cleans up correctly with `worktree.useRelativePaths`, and edits made during creation show up when `core.trustctime` is false.

**Additions**

- `cowwt recover`, `cowwt add --verify`, `cowwt compact --fast` and `--dry-run`, `cowwt doctor --verify-content`.
- Settings `verify`, `jobs` and `[copy_ignored] local_from`.
- `compact` uses far less CPU time and runs at background priority by default.
