/** 页面文案。标题写成短句数组，每个短句不会在中间换行。 */

export const REPO = 'https://github.com/congwa/cowwt'
export const INSTALL = ['npm install -g cowwt', 'cowwt setup']

/** 首屏标题，两种语言相同 */
export const HEADLINE = ['Copy-on-Write', 'Worktree']

/** 反引号中的内容以等宽字体显示 */
const zh = {
  title: 'cowwt：解决 git worktree 占用磁盘的问题',
  description: '解决 git worktree 越开越占磁盘的问题：用写时复制让工作区共享相同的数据，只有改动的部分才占空间。支持 macOS、Linux 和 Windows。',
  nav: { label: '主导航', how: '原理', numbers: '实测', platforms: '平台' },
  hero: {
    lead: '解决 worktree 越开越占磁盘的问题。',
    body: 'cowwt 用写时复制让工作区共享相同的数据，只有改动的部分才占空间。实测新增占用从约 157 MB 降到约 8 MB。',
    install: '用 npm 安装',
    how: '看它怎么做到',
  },
  acts: [
    {
      title: ['多开一个，', '不多存一份。'],
      body: '原生 `git worktree add` 每次都重写一份完整的文件。接管之后命令不变，新工作区直接引用磁盘上已有的数据，再由 git 核对内容。线框方块就是共享的部分。',
    },
    {
      title: ['改了多少，', '才占多少。'],
      body: '这就是写时复制：修改文件时，文件系统只为改动的部分分配新空间，也就是图中唯一有颜色的方块。原来的工作区不受影响。',
    },
    {
      title: ['依赖目录，', '也一起共享。'],
      body: '真正占地方的往往是 `node_modules`、`target` 和 `.venv`。cowwt 把它们一起共享过来，并修正里面写死的绝对路径，不用重装就能接着构建。',
    },
    {
      title: ['同时开五个，', '也不是五份。'],
      body: '每个分支、每个 AI 编程工具都可以有自己的工作区，磁盘占用不会跟着成倍增加。各自的改动互不影响。',
    },
    {
      title: ['中途出错，', '退回原生 git。'],
      body: '任何一步失败，cowwt 都会清理干净，改用原生 git 检出。省空间不以出错为代价，文件内容始终由 git 把关。',
    },
  ],
  numbers: {
    title: ['157 MB，', '降到 8 MB。'],
    disk: '每个工作区新增的磁盘占用',
    time: '创建一个工作区的用时',
    rows: ['原生 git，不含依赖', 'cowwt，只带源码', 'cowwt，连同 node_modules'],
    note: '在一台 Apple 芯片 Mac 上，用 2 万个源码文件加 6 万个 node_modules 文件的合成仓库测得，磁盘占用为约数。接管之后，其他 git 命令每次大约多花 1.3 ms。',
  },
  platforms: {
    title: ['能不能省，', '看文件系统。'],
    head: ['系统', '支持写时复制的文件系统', '不支持时'],
    rows: [
      ['macOS', 'APFS，整目录一次克隆', '正常检出，只拷贝 .env 之类的小文件'],
      ['Linux', 'Btrfs、开启 reflink 的 XFS、bcachefs', '同上，或用 fuse-overlayfs 共享缓存'],
      ['Windows', 'ReFS、Dev Drive', 'NTFS 上正常检出，只拷贝小文件'],
    ],
  },
  install: {
    title: ['装好之后，', '照常用 git。'],
    copy: '复制',
    copied: '已复制',
    notes: [
      '需要 Node.js 18 或更高版本，启用后重新打开终端生效。没有 Node.js，可以按 GitHub 上的说明安装。',
      '以后用 `npm install -g cowwt@latest` 升级，不用重新启用。',
      '只接管 worktree 的 `add`、`remove`、`prune`，其余命令原样交给 git。',
      '想用回原生行为，在命令前加 `COWWT_BYPASS=1`。',
      '不想用了，`cowwt uninstall` 完整撤销，工作区不受影响。',
    ],
  },
  license: '源码公开，仅限非商业用途。PolyForm Noncommercial 1.0.0',
  switchTo: 'Switch to English',
}

export type Content = typeof zh

const en: Content = {
  title: 'cowwt: stop git worktrees from eating your disk',
  description: 'Stop git worktrees from eating your disk. cowwt uses copy-on-write so that worktrees share the same data and only your changes take up space, on macOS, Linux and Windows.',
  nav: { label: 'Main', how: 'How it works', numbers: 'Numbers', platforms: 'Platforms' },
  hero: {
    lead: 'Stop worktrees from eating your disk.',
    body: 'cowwt uses copy-on-write so that worktrees share the same data and only your changes take up space. In our test, extra disk use fell from about 157 MB to about 8 MB.',
    install: 'Install with npm',
    how: 'See how it works',
  },
  acts: [
    {
      title: ['Add a worktree,', 'not a copy.'],
      body: 'Plain `git worktree add` writes every file again. With cowwt the command stays the same, but the new worktree points at data already on disk, and git verifies the result. The outlined blocks are shared.',
    },
    {
      title: ['Pay only for', 'what you change.'],
      body: 'That is copy-on-write: when you edit a file, the file system allocates new space only for the parts that changed, shown as the only blocks in color. The original worktree is not affected.',
    },
    {
      title: ['Dependencies', 'are shared too.'],
      body: 'The real weight is often in `node_modules`, `target` and `.venv`. cowwt shares those as well and corrects the absolute paths inside them, so you can keep building without a reinstall.',
    },
    {
      title: ['Five worktrees,', 'not five copies.'],
      body: 'Every branch and every AI coding tool can have a worktree of its own without multiplying your disk use. Changes in one never affect another.',
    },
    {
      title: ['If a step fails,', 'git takes over.'],
      body: 'cowwt cleans up and falls back to a plain git checkout. Saving space never comes at the cost of correctness: git always has the final say on what your files contain.',
    },
  ],
  numbers: {
    title: ['157 MB,', 'down to 8 MB.'],
    disk: 'Extra disk space per worktree',
    time: 'Time to create one worktree',
    rows: ['Plain git, no dependencies', 'cowwt, source only', 'cowwt, with node_modules'],
    note: 'Measured on an Apple silicon Mac with a synthetic repository of 20,000 source files and 60,000 node_modules files. Disk figures are approximate. Once cowwt has taken over, every other git command takes about 1.3 ms longer.',
  },
  platforms: {
    title: ['Savings depend on', 'your file system.'],
    head: ['System', 'Copy-on-write file systems', 'Otherwise'],
    rows: [
      ['macOS', 'APFS, a whole directory in one call', 'Normal checkout; copies only small files such as .env'],
      ['Linux', 'Btrfs, XFS with reflink, bcachefs', 'Same, or share caches through fuse-overlayfs'],
      ['Windows', 'ReFS, Dev Drive', 'Normal checkout on NTFS; copies only small files'],
    ],
  },
  install: {
    title: ['Install once.', 'Use git as usual.'],
    copy: 'Copy',
    copied: 'Copied',
    notes: [
      'Requires Node.js 18 or later. Open a new terminal after setup. No Node.js? See GitHub for other ways to install.',
      'Upgrade with `npm install -g cowwt@latest`. No need to run setup again.',
      'Only worktree `add`, `remove` and `prune` are handled. Everything else goes straight to git.',
      'For native behavior, put `COWWT_BYPASS=1` in front of a command.',
      'Changed your mind? `cowwt uninstall` reverts everything and leaves your worktrees alone.',
    ],
  },
  license: 'Source available for noncommercial use. PolyForm Noncommercial 1.0.0',
  switchTo: '切换到中文',
}

export const CONTENT = { zh, en }
export type Lang = keyof typeof CONTENT

/** 每种语言一个网址，相对于网站根目录 */
export const PATHS: Record<Lang, string> = { en: '', zh: 'zh/' }
/** 记住访客选择的语言 */
export const LANG_KEY = 'cowwt-lang'
