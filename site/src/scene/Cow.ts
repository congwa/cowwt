import * as THREE from 'three'
import { RoundedBoxGeometry } from 'three/examples/jsm/geometries/RoundedBoxGeometry.js'
import { BLOCKS, PIVOT, WRITTEN, type Part, type Tone } from './cowShape'

export interface Pose {
  x: number
  z: number
  /** 朝向，弧度 */
  turn: number
  /** 0 为实心数据块，1 为工程图样式的共享引用 */
  shared: number
  /** 被写入的方块：0 未写，0–1 弹出并变色，1 落回原位 */
  written: number
  /** 0 站立，1 卧下 */
  rest: number
  /** 0 完整，1 完全散落 */
  scatter: number
  /** 逐层重建的进度，仅在 scatter 期间有意义 */
  rebuild: number
  /** 迈步幅度与相位 */
  stride: number
  phase: number
  nod: number
  look: number
  tail: number
  breath: number
  blink: number
  /** 落地冲击造成的下蹲 */
  squash: number
  /** 0 不可见 */
  size: number
}

export const REST_POSE: Pose = {
  x: 0,
  z: 0,
  turn: 0,
  shared: 0,
  written: 0,
  rest: 0,
  scatter: 0,
  rebuild: 0,
  stride: 0,
  phase: 0,
  nod: 0,
  look: 0,
  tail: 0,
  breath: 0,
  blink: 0,
  squash: 0,
  size: 1,
}

const TONES: Record<Tone, number> = {
  hide: 0xffffff,
  patch: 0x242425,
  nose: 0xacacae,
  horn: 0xd6d6d8,
  hoof: 0x2f2f30,
  eye: 0x0c0d0e,
  nostril: 0x565658,
}
export const WRITTEN_COLOR = 0xff4a1c

const geometry = new RoundedBoxGeometry(0.94, 0.94, 0.94, 3, 0.13)

/** 共享的方块画成工程图：深色描边，面内按原色的深浅填灰。 */
function outlined(material: THREE.MeshStandardMaterial) {
  material.onBeforeCompile = (shader) => {
    shader.vertexShader = shader.vertexShader
      .replace('#include <common>', '#include <common>\nattribute float aShared;\nvarying float vShared;\nvarying vec3 vCell;')
      .replace('#include <begin_vertex>', '#include <begin_vertex>\nvShared = aShared;\nvCell = abs(position);')
    shader.fragmentShader = shader.fragmentShader
      .replace('#include <common>', '#include <common>\nvarying float vShared;\nvarying vec3 vCell;')
      .replace(
        '#include <opaque_fragment>',
        `
        float top = max(vCell.x, max(vCell.y, vCell.z));
        float low = min(vCell.x, min(vCell.y, vCell.z));
        float mid = vCell.x + vCell.y + vCell.z - top - low;
        float edge = 0.4;
        float inside = 1.0 - smoothstep(edge - fwidth(mid), edge + fwidth(mid), mid);
        float light = 0.86 + 0.14 * clamp(normal.y * 0.6 + normal.z * 0.6, 0.0, 1.0);
        vec3 fill = mix(vec3(0.36), vec3(0.86), smoothstep(0.0, 0.9, diffuseColor.g)) * light;
        outgoingLight = mix(outgoingLight, mix(vec3(0.012), fill, inside), vShared);
        #include <opaque_fragment>`,
      )
  }
  return material
}

const material = outlined(new THREE.MeshStandardMaterial({ roughness: 0.62, metalness: 0 }))

const clamp01 = (v: number) => Math.min(1, Math.max(0, v))
const smooth = (v: number) => {
  const t = clamp01(v)
  return t * t * (3 - 2 * t)
}

const partMatrix = Object.fromEntries(Object.keys(PIVOT).map((k) => [k, new THREE.Matrix4()])) as Record<Part, THREE.Matrix4>
const m = new THREE.Matrix4()
const q = new THREE.Quaternion()
const q2 = new THREE.Quaternion()
const e = new THREE.Euler()
const v = new THREE.Vector3()
const s = new THREE.Vector3()
const color = new THREE.Color()

export class Cow {
  readonly object: THREE.InstancedMesh
  private readonly shared: THREE.InstancedBufferAttribute
  private readonly tones: THREE.Color[]
  private readonly hide = new THREE.Color(TONES.hide)
  private readonly ink = new THREE.Color(WRITTEN_COLOR)

  constructor(
    patch = TONES.patch,
    private readonly written = WRITTEN,
  ) {
    const g = geometry.clone()
    this.shared = new THREE.InstancedBufferAttribute(new Float32Array(BLOCKS.length), 1)
    this.shared.setUsage(THREE.DynamicDrawUsage)
    g.setAttribute('aShared', this.shared)
    this.object = new THREE.InstancedMesh(g, material, BLOCKS.length)
    this.object.instanceMatrix.setUsage(THREE.DynamicDrawUsage)
    this.object.castShadow = true
    this.object.receiveShadow = true
    this.object.frustumCulled = false
    this.tones = BLOCKS.map((b) => new THREE.Color(b.tone === 'patch' ? patch : TONES[b.tone]))
    this.tones.forEach((c, i) => this.object.setColorAt(i, c))
  }

  set(p: Pose) {
    const { object } = this
    object.visible = p.size > 0.001
    if (!object.visible) return
    object.position.set(p.x, 0, p.z)
    object.rotation.y = p.turn
    object.scale.setScalar(p.size)

    const drop = p.rest * 2.05 + p.squash * 0.9
    this.pose('body', 0, 0, 0, -drop, 0)
    this.pose('head', p.nod - p.rest * 0.1, p.look, 0, -drop + p.breath * 0.12, 0)
    this.pose('tail', 0, 0, 0, -drop, 0, p.tail)
    const swing = p.stride * 0.55
    const fold = p.rest * 1.45
    this.pose('legFL', Math.sin(p.phase) * swing + fold, 0, 0, -drop + p.squash * 0.75, 0)
    this.pose('legFR', Math.sin(p.phase + Math.PI) * swing + fold, 0, 0, -drop + p.squash * 0.75, 0)
    this.pose('legBL', Math.sin(p.phase + Math.PI) * swing + fold, 0, 0, -drop + p.squash * 0.75, 0)
    this.pose('legBR', Math.sin(p.phase) * swing + fold, 0, 0, -drop + p.squash * 0.75, 0)

    const shared = this.shared.array as Float32Array
    for (let i = 0; i < BLOCKS.length; i++) {
      const b = BLOCKS[i]
      v.set(b.x, b.y + 0.5, b.z).applyMatrix4(partMatrix[b.part])
      q.setFromRotationMatrix(partMatrix[b.part])
      if (b.part === 'body') {
        v.y += (b.y - 3) * p.breath * 0.035 - p.squash * (b.y - 3) * 0.05
        v.z *= 1 + p.breath * 0.02 + p.squash * 0.05
      }

      let size = 1
      let sharedNow = p.shared
      const written = this.written.has(i)
      if (written && p.written > 0) {
        // 先弹出、变色、变实心，再落回原位
        const t = clamp01(p.written * 1.35 - b.r1 * 0.35)
        const pop = Math.sin(smooth(t) * Math.PI) * 2.1 + smooth(t) * 0.12
        v.x += b.nx * pop * 0.25
        v.z += Math.sign(b.z) * pop
        v.y += pop * 0.3
        size = 1 + Math.sin(smooth(t) * Math.PI) * 0.12
        sharedNow = p.shared * (1 - smooth(t * 2.5))
        color.copy(this.tones[i]).lerp(this.ink, smooth(t * 2.5))
        object.setColorAt(i, color)
      } else if (written) {
        object.setColorAt(i, this.tones[i])
      }
      s.setScalar(size)
      if (b.tone === 'eye') {
        // 闭眼：上半格变回皮毛，下半格压成一条线
        if (b.y === 9) object.setColorAt(i, color.copy(this.tones[i]).lerp(this.hide, p.blink > 0.4 ? 1 : 0))
        else s.y = 1 - p.blink * 0.7
      }

      if (p.scatter > 0) {
        // 从上到下松开，落地后再按“检出顺序”从脚到头逐层归位
        const fall = smooth(p.scatter * 1.7 - (b.y / 12) * 0.35 - b.r1 * 0.35)
        const back = smooth(p.rebuild * 1.9 - (b.y / 12) * 0.75 - b.r2 * 0.15)
        const k = fall * (1 - back)
        const angle = b.r2 * Math.PI * 2
        const radius = Math.sqrt(b.r1) * 12
        const gx = Math.cos(angle) * radius
        const gz = Math.sin(angle) * radius * 0.8
        const hop = Math.sin(clamp01(k) * Math.PI) * (1.2 + b.r3 * 3)
        v.x += (gx - v.x) * k
        v.z += (gz - v.z) * k
        v.y += (0.47 - v.y) * k * k + hop * (back > 0 ? 1.4 : 0.6)
        e.set(0, b.r3 * 6 * k, 0)
        q.multiply(q2.setFromEuler(e))
      }

      m.compose(v, q, s)
      object.setMatrixAt(i, m)
      shared[i] = sharedNow
    }
    object.instanceMatrix.needsUpdate = true
    if (object.instanceColor) object.instanceColor.needsUpdate = true
    this.shared.needsUpdate = true
  }

  private pose(part: Part, pitch: number, yaw: number, dx: number, dy: number, dz: number, roll = 0) {
    const [px, py, pz] = PIVOT[part]
    e.set(roll, yaw, pitch)
    partMatrix[part]
      .makeRotationFromEuler(e)
      .setPosition(0, 0, 0)
    m.makeTranslation(-px, -py, -pz)
    partMatrix[part].multiply(m)
    m.makeTranslation(px + dx, py + dy, pz + dz)
    partMatrix[part].premultiply(m)
  }
}
