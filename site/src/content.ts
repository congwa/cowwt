/** 页面文案。标题写成短句数组，每个短句不会在中间换行。 */

export const REPO = 'https://github.com/congwa/cowwt'
export const INSTALL = [`cargo install --git ${REPO} cowwt-cli`, 'cowwt setup']

/** 反引号中的内容以等宽字体显示 */
const zh = {
  title: 'cowwt：让 git worktree 自动走写时复制',
  nav: { label: '主导航', how: '原理', numbers: '实测', platforms: '平台' },
  hero: {
    title: ['一头牛，', '变一群。'],
    body: 'cowwt 让 `git worktree` 自动走写时复制。新工作区共享同一份数据块，创建更快，几乎不占磁盘，依赖和构建缓存也一起就位。',
    install: '安装 cowwt',
    how: '看它怎么做到',
  },
  acts: [
    {
      title: ['新的工作区，', '旧的数据块。'],
      body: '照常敲 `git worktree add`。cowwt 只克隆引用，不搬数据，再让 git 自己核对收口。线框方块和原来那头牛共用同一份存储。',
    },
    {
      title: ['改哪块，', '才占哪块。'],
      body: '写入时，文件系统只为改动的部分分配新空间，也就是图中唯一有颜色的方块。原来的工作区原封不动。',
    },
    {
      title: ['依赖不用重装。'],
      body: '被 git 忽略的 `node_modules`、`target`、`.venv` 会一起带过来，里面写死的绝对路径也会修正。打开新工作区就能接着构建。',
    },
    {
      title: ['几个任务，', '各走各的。'],
      body: '每个分支、每个 AI 编程工具都有自己的工作区。写时复制保证谁也碰不到谁的文件。',
    },
    {
      title: ['散了架，', '也能站回来。'],
      body: '任何加速步骤失败，cowwt 都会清理干净，退回原生 git 检出。文件内容对不对，始终由 git 把关。',
    },
  ],
  numbers: {
    title: ['半秒，', '8 MB。'],
    time: '创建一个工作区的用时',
    disk: '新增的磁盘占用',
    rows: ['原生 git，不含依赖', 'cowwt，只带源码', 'cowwt，连同 node_modules'],
    note: '在一台 Apple 芯片 Mac 上，用 2 万个源码文件加 6 万个 node_modules 文件的合成仓库测得，磁盘占用为约数。接管之后，其他 git 命令每次大约多花 1.3 ms。',
  },
  platforms: {
    title: ['三个系统，', '都先实测再启用。'],
    head: ['系统', '支持写时复制的文件系统', '不支持时'],
    rows: [
      ['macOS', 'APFS，整目录一次克隆', '正常检出，只拷贝 .env 之类的小文件'],
      ['Linux', 'Btrfs、开启 reflink 的 XFS、bcachefs', '同上，或用 fuse-overlayfs 共享缓存'],
      ['Windows', 'ReFS、Dev Drive', 'NTFS 上正常检出，只拷贝小文件'],
    ],
  },
  install: {
    title: ['装一次，', '然后忘掉它。'],
    copy: '复制',
    copied: '已复制',
    notes: [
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
  title: 'cowwt: copy-on-write for git worktree',
  nav: { label: 'Main', how: 'How it works', numbers: 'Numbers', platforms: 'Platforms' },
  hero: {
    title: ['One cow.', 'Whole herd.'],
    body: 'cowwt makes `git worktree` copy-on-write, automatically. New worktrees share the same data blocks, so they are created faster, take almost no disk, and arrive with dependencies and build caches in place.',
    install: 'Install cowwt',
    how: 'See how it works',
  },
  acts: [
    {
      title: ['New worktree,', 'same old blocks.'],
      body: 'Type `git worktree add` as usual. cowwt clones references instead of moving data, then lets git verify the result. The outlined blocks share storage with the original cow.',
    },
    {
      title: ['Pay only for', 'what you change.'],
      body: 'When you write, the file system allocates new space only for the parts that changed: the only blocks in color. The original worktree stays exactly as it was.',
    },
    {
      title: ['Skip the', 'reinstall.'],
      body: 'Ignored directories like `node_modules`, `target` and `.venv` come along, with the absolute paths inside them corrected. Open the new worktree and keep building.',
    },
    {
      title: ['Many tasks,', 'separate paths.'],
      body: 'Every branch and every AI coding tool gets a worktree of its own. Copy-on-write makes sure none of them can touch another one’s files.',
    },
    {
      title: ['Falls apart?', 'Gets back up.'],
      body: 'If any acceleration step fails, cowwt cleans up and falls back to a plain git checkout. Git always has the final say on what your files contain.',
    },
  ],
  numbers: {
    title: ['Half a second,', '8 MB.'],
    time: 'Time to create one worktree',
    disk: 'Extra disk space',
    rows: ['Plain git, no dependencies', 'cowwt, source only', 'cowwt, with node_modules'],
    note: 'Measured on an Apple silicon Mac with a synthetic repository of 20,000 source files and 60,000 node_modules files. Disk figures are approximate. Once cowwt has taken over, every other git command takes about 1.3 ms longer.',
  },
  platforms: {
    title: ['Three systems,', 'tested before use.'],
    head: ['System', 'Copy-on-write file systems', 'Otherwise'],
    rows: [
      ['macOS', 'APFS, a whole directory in one call', 'Normal checkout; copies only small files such as .env'],
      ['Linux', 'Btrfs, XFS with reflink, bcachefs', 'Same, or share caches through fuse-overlayfs'],
      ['Windows', 'ReFS, Dev Drive', 'Normal checkout on NTFS; copies only small files'],
    ],
  },
  install: {
    title: ['Install once.', 'Forget about it.'],
    copy: 'Copy',
    copied: 'Copied',
    notes: [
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
