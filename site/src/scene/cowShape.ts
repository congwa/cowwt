/** 奶牛的体素造型。每个方块代表一个数据块，奶牛面朝 +x。 */

export type Part = 'body' | 'head' | 'tail' | 'legFL' | 'legFR' | 'legBL' | 'legBR'
export type Tone = 'hide' | 'patch' | 'nose' | 'horn' | 'hoof' | 'eye' | 'nostril'

export interface Block {
  x: number
  y: number
  z: number
  part: Part
  tone: Tone
  /** 朝外的方向，写入时方块沿它弹出 */
  nx: number
  ny: number
  nz: number
  /** 稳定的伪随机数，决定散落位置与时序 */
  r1: number
  r2: number
  r3: number
}

/** 各部位的转轴 */
export const PIVOT: Record<Part, [number, number, number]> = {
  body: [0, 5, 0],
  head: [4.5, 7, 0],
  tail: [-5.5, 7, 0],
  legFL: [3.5, 3, 1.5],
  legFR: [3.5, 3, -1.5],
  legBL: [-3.5, 3, 1.5],
  legBR: [-3.5, 3, -1.5],
}

/** 花斑：椭球范围内的皮毛方块为黑色 */
const PATCHES: [number, number, number, number, number, number][] = [
  [-3, 7, 2, 2.3, 1.9, 2.2],
  [1.6, 5, 2.6, 1.8, 1.5, 1.4],
  [2.6, 7.4, -1.4, 1.9, 1.5, 1.9],
  [-1.9, 5.2, -2.6, 1.7, 1.9, 1.4],
  [-5, 4, -1, 1.2, 1.4, 1.4],
  [6, 10, 1.9, 1.7, 1.9, 1.2],
]

const isPatch = (x: number, y: number, z: number) =>
  PATCHES.some(
    ([cx, cy, cz, a, b, c]) => ((x - cx) / a) ** 2 + ((y - cy) / b) ** 2 + ((z - cz) / c) ** 2 <= 1,
  )

function hash(x: number, y: number, z: number, seed: number) {
  const s = Math.sin(x * 127.1 + y * 311.7 + z * 74.7 + seed * 53.3) * 43758.5453
  return s - Math.floor(s)
}

function build(): Block[] {
  const cells = new Map<string, { x: number; y: number; z: number; part: Part; tone?: Tone }>()
  const put = (x: number, y: number, z: number, part: Part, tone?: Tone) =>
    cells.set(`${x},${y},${z}`, { x, y, z, part, tone })

  // 躯干，去掉四条长棱让轮廓变圆
  for (let x = -5; x <= 4; x++)
    for (let y = 3; y <= 7; y++)
      for (let z = -2; z <= 2; z++) {
        const edges = +(Math.abs(z) === 2) + +(y === 3 || y === 7) + +(x === -5 || x === 4)
        if (edges < 2) put(x, y, z, 'body')
      }

  // 四条腿
  const legs: [Part, number, number][] = [
    ['legFL', 3, 1],
    ['legFR', 3, -2],
    ['legBL', -4, 1],
    ['legBR', -4, -2],
  ]
  for (const [part, lx, lz] of legs)
    for (let y = 0; y <= 2; y++)
      for (let dx = 0; dx < 2; dx++)
        for (let dz = 0; dz < 2; dz++) put(lx + dx, y, lz + dz, part, y === 0 ? 'hoof' : 'hide')

  // 补上腿根与肩部的缺口
  for (const z of [-2, 2]) for (const x of [-4, -3, 3, 4]) put(x, 3, z, 'body')
  for (const z of [-2, 2]) for (const y of [4, 5, 6]) put(4, y, z, 'body')
  for (const z of [-1, 0, 1]) put(4, 3, z, 'body')

  // 乳房
  for (const x of [-1, 0]) for (const z of [-0.5, 0.5]) put(x, 2, z, 'body', 'nose')

  // 头
  for (let x = 5; x <= 8; x++)
    for (let y = 6; y <= 10; y++)
      for (let z = -2; z <= 2; z++) {
        const edges = +(Math.abs(z) === 2) + +(y === 6 || y === 10) + +(x === 5 || x === 8)
        if (edges < 3) put(x, y, z, 'head')
      }
  // 口鼻
  for (let y = 6; y <= 7; y++)
    for (let z = -2; z <= 2; z++) put(9, y, z, 'head', y === 7 && Math.abs(z) === 1 ? 'nostril' : 'nose')
  // 眼睛
  for (const y of [8, 9]) for (const z of [-1, 1]) put(8, y, z, 'head', 'eye')
  // 角与耳
  for (const s of [-1, 1]) {
    put(6, 11, 1.5 * s, 'head', 'horn')
    put(6, 9, 3 * s, 'head', s > 0 ? 'patch' : 'hide')
    put(6, 9, 4 * s, 'head', s > 0 ? 'patch' : 'hide')
  }

  // 尾巴
  for (let y = 7; y >= 3; y--) put(-6, y, 0, 'tail', y <= 3 ? 'patch' : 'hide')

  const out: Block[] = []
  for (const c of cells.values()) {
    const { x, y, z, part } = c
    const has = (a: number, b: number, d: number) => cells.has(`${a},${b},${d}`)
    // 六面都被挡住的方块永远看不见
    if (has(x + 1, y, z) && has(x - 1, y, z) && has(x, y + 1, z) && has(x, y - 1, z) && has(x, y, z + 1) && has(x, y, z - 1))
      continue
    const [px, py, pz] = part === 'head' ? [6.5, 8, 0] : [Math.max(-3, Math.min(2.5, x)), 5, 0]
    let nx = x - px
    let ny = y - py
    let nz = z - pz
    const l = Math.hypot(nx, ny, nz) || 1
    nx /= l
    ny /= l
    nz /= l
    out.push({
      x,
      y,
      z,
      part,
      tone: c.tone ?? (isPatch(x, y, z) ? 'patch' : 'hide'),
      nx,
      ny,
      nz,
      r1: hash(x, y, z, 1),
      r2: hash(x, y, z, 2),
      r3: hash(x, y, z, 3),
    })
  }
  return out
}

export const BLOCKS = build()

/** 躯干朝向镜头一侧、落在这些圆内的方块，表示被写入的部分。 */
export const flank = (...spots: [x: number, y: number, r: number][]) =>
  new Set(
    BLOCKS.flatMap((b, i) =>
      b.part === 'body' && b.z === -2 && b.y >= 4 && spots.some(([x, y, r]) => Math.hypot(b.x - x, b.y - y) <= r) ? [i] : [],
    ),
  )

export const WRITTEN = flank([1.5, 5, 1.5], [-4, 6, 1.1])
