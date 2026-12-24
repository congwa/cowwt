import * as THREE from 'three'
import { RoomEnvironment } from 'three/examples/jsm/environments/RoomEnvironment.js'
import { RoundedBoxGeometry } from 'three/examples/jsm/geometries/RoundedBoxGeometry.js'
import { Cow, REST_POSE, type Pose } from './Cow'
import { flank } from './cowShape'

/** 滚动进度 P：整数为某一幕完全展示，见 ACTS。 */
export const ACTS = ['hero', 'clone', 'write', 'carry', 'herd', 'fallback', 'install'] as const

type Keys = [number, number][]

/** 在关键帧之间平滑插值，两端保持不变。 */
function track(p: number, keys: Keys) {
  if (p <= keys[0][0]) return keys[0][1]
  for (let i = 1; i < keys.length; i++) {
    const [b, vb] = keys[i]
    if (p <= b) {
      const [a, va] = keys[i - 1]
      const t = (p - a) / (b - a)
      return va + (vb - va) * t * t * (3 - 2 * t)
    }
  }
  return keys[keys.length - 1][1]
}

const FACING = -2.25

/** 牛群中其余成员：各自的位置、花斑深浅与改动过的方块 */
const HERD = [
  { x: 16, z: -3, patch: 0x505052, lag: 0.05, written: flank([2, 5.5, 1.1]) },
  { x: -9, z: -15, patch: 0x808082, lag: 0.1, written: flank([-2, 4.5, 1.2]) },
  { x: 7, z: -20, patch: 0x343435, lag: 0.16, written: flank([0, 6, 1], [3, 4, 0.5]) },
  { x: 23, z: -21, patch: 0xa2a2a4, lag: 0.22, written: flank([-3.5, 5, 1.2]) },
]

const CRATES: { label: string; size: [number, number, number]; at: [number, number, number]; color: number; from: number }[] = [
  { label: 'node_modules', size: [6.4, 3, 4.6], at: [-1.6, 9.55, 0], color: 0x2a2a2b, from: 2.62 },
  { label: 'target', size: [4.4, 2.3, 3.8], at: [-2.2, 12.25, 0.1], color: 0x8b8b8d, from: 2.8 },
  { label: '.venv', size: [2.9, 1.7, 2.8], at: [-1.5, 14.3, -0.1], color: 0xf4f4f4, from: 2.98 },
]

function labelTexture(text: string, color: number, ratio: number) {
  const c = document.createElement('canvas')
  c.height = 256
  c.width = Math.round(256 * ratio)
  const g = c.getContext('2d')!
  g.fillStyle = `#${color.toString(16).padStart(6, '0')}`
  g.fillRect(0, 0, c.width, c.height)
  // 按底色深浅选择黑字或白字
  g.fillStyle = ((color >> 8) & 255) > 110 ? '#0c0d0e' : '#ffffff'
  let px = 96
  g.font = `700 ${px}px "JetBrains Mono Variable", ui-monospace, monospace`
  const fit = (c.width * 0.8) / g.measureText(text).width
  if (fit < 1) px *= fit
  g.font = `700 ${px}px "JetBrains Mono Variable", ui-monospace, monospace`
  g.textAlign = 'center'
  g.textBaseline = 'middle'
  g.fillText(text, c.width / 2, c.height / 2)
  const t = new THREE.CanvasTexture(c)
  t.colorSpace = THREE.SRGBColorSpace
  t.anisotropy = 8
  return t
}

function makeCrate(label: string, [w, h, d]: [number, number, number], color: number) {
  const group = new THREE.Group()
  const box = new THREE.Mesh(
    new RoundedBoxGeometry(w, h, d, 3, 0.18),
    new THREE.MeshStandardMaterial({ color, roughness: 0.6 }),
  )
  box.castShadow = box.receiveShadow = true
  group.add(box)
  const map = labelTexture(label, color, (w - 0.5) / (h - 0.5))
  for (const side of [1, -1]) {
    const face = new THREE.Mesh(
      new THREE.PlaneGeometry(w - 0.5, h - 0.5),
      new THREE.MeshStandardMaterial({ map, roughness: 0.6 }),
    )
    face.position.z = side * (d / 2 + 0.006)
    if (side < 0) face.rotation.y = Math.PI
    face.receiveShadow = true
    group.add(face)
  }
  return group
}

export class Stage {
  private readonly renderer: THREE.WebGLRenderer
  private readonly scene = new THREE.Scene()
  private readonly camera = new THREE.PerspectiveCamera(26, 1, 1, 400)
  private readonly key = new THREE.DirectionalLight(0xffffff, 2.5)
  private readonly origin = new Cow()
  private readonly clone = new Cow()
  private readonly herd = HERD.map((h) => new Cow(h.patch, h.written))
  private readonly crates = CRATES.map((c) => makeCrate(c.label, c.size, c.color))
  private readonly pack = new THREE.Group()
  private before = performance.now()
  private still: boolean
  private readonly observer: ResizeObserver
  private target = 0
  private progress = 0
  private pointer = { x: 0, y: 0 }
  private look = { x: 0, y: 0 }
  private frame = 0
  private width = 1
  private height = 1
  private dirty = true
  private time = 0

  constructor(
    private readonly canvas: HTMLCanvasElement,
    still: boolean,
  ) {
    this.still = still
    this.renderer = new THREE.WebGLRenderer({ canvas, antialias: true, alpha: true, powerPreference: 'high-performance' })
    this.renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2))
    this.renderer.shadowMap.enabled = true
    this.renderer.shadowMap.type = THREE.PCFShadowMap
    this.renderer.toneMapping = THREE.NeutralToneMapping
    this.renderer.toneMappingExposure = 1

    const pmrem = new THREE.PMREMGenerator(this.renderer)
    this.scene.environment = pmrem.fromScene(new RoomEnvironment(), 0.04).texture
    this.scene.environmentIntensity = 0.55
    pmrem.dispose()

    this.key.castShadow = true
    this.key.shadow.mapSize.set(2048, 2048)
    this.key.shadow.radius = 5
    this.key.shadow.bias = -0.0006
    this.key.shadow.normalBias = 0.04
    this.scene.add(this.key, this.key.target)

    const ground = new THREE.Mesh(new THREE.PlaneGeometry(400, 400), new THREE.ShadowMaterial({ opacity: 0.26 }))
    ground.rotation.x = -Math.PI / 2
    ground.receiveShadow = true
    this.scene.add(ground)

    this.scene.add(this.origin.object, this.clone.object, ...this.herd.map((c) => c.object))
    this.pack.add(...this.crates)
    this.scene.add(this.pack)

    this.observer = new ResizeObserver(() => this.resize())
    this.observer.observe(canvas)
    this.resize()
    window.addEventListener('pointermove', this.onPointer, { passive: true })
    document.addEventListener('visibilitychange', this.onVisible)
    this.loop()
  }

  /** 设定滚动目标；画面会平滑追上。 */
  scrollTo(p: number, jump = false) {
    this.target = p
    if (jump || this.still) this.progress = p
    this.dirty = true
  }

  /** 切换“减少动态效果”：静止时只在滚动后重绘一次。 */
  setStill(still: boolean) {
    this.still = still
    this.dirty = true
  }

  dispose() {
    cancelAnimationFrame(this.frame)
    this.observer.disconnect()
    window.removeEventListener('pointermove', this.onPointer)
    document.removeEventListener('visibilitychange', this.onVisible)
    this.renderer.dispose()
  }

  private onPointer = (e: PointerEvent) => {
    this.pointer.x = (e.clientX / window.innerWidth) * 2 - 1
    this.pointer.y = (e.clientY / window.innerHeight) * 2 - 1
  }

  private onVisible = () => {
    cancelAnimationFrame(this.frame)
    if (!document.hidden) {
      this.before = performance.now()
      this.loop()
    }
  }

  private resize() {
    this.width = this.canvas.clientWidth || 1
    this.height = this.canvas.clientHeight || 1
    this.renderer.setSize(this.width, this.height, false)
    this.dirty = true
  }

  private loop = () => {
    this.frame = requestAnimationFrame(this.loop)
    const now = performance.now()
    const dt = Math.min((now - this.before) / 1000, 0.05)
    this.before = now
    if (this.still) {
      if (!this.dirty) return
    } else {
      this.time += dt
      const ease = 1 - Math.exp(-dt * 7)
      this.progress += (this.target - this.progress) * ease
      this.look.x += (this.pointer.x - this.look.x) * ease * 0.6
      this.look.y += (this.pointer.y - this.look.y) * ease * 0.6
    }
    this.dirty = false
    this.update(this.progress, this.time)
    this.renderer.render(this.scene, this.camera)
  }

  private update(p: number, t: number) {
    const idle = (lag: number): Partial<Pose> => {
      const beat = (t + lag * 9) % 4.3
      return {
        breath: Math.sin(t * 1.7 + lag * 20) * 0.5 + 0.5,
        tail: Math.sin(t * 2.1 + lag * 13) * 0.32,
        blink: beat < 0.16 ? Math.sin((beat / 0.16) * Math.PI) : 0,
      }
    }

    // 卧下后头部低垂、不再跟随指针
    const rest = track(p, [[5.62, 0], [6, 1]])
    const attention = 1 - rest
    const lookAt = { look: -this.look.x * 0.45 * attention, nod: -this.look.y * 0.16 * attention }

    this.origin.set({
      ...REST_POSE,
      ...idle(0),
      ...lookAt,
      x: track(p, [[0.5, 0], [1, 6.5], [1.6, 6.5], [2, 11], [2.55, 11], [2.9, 40], [3.5, 40], [3.51, 0]]),
      z: track(p, [[0.5, 0], [1, -5.5], [2, -15], [2.55, -15], [2.9, -20], [3.5, -20], [3.51, 0]]),
      turn: FACING + track(p, [[0, 0], [0.5, 0.12], [1, 0.1], [4.6, 0], [5, 0.35], [5.7, 0.35], [6, 0.05]]),
      stride: track(p, [[0.55, 0], [0.7, 0.7], [0.9, 0.7], [1, 0], [2.55, 0], [2.6, 0.9], [2.9, 0.9], [3, 0]]),
      phase: p * 26,
      scatter: track(p, [[4.98, 0], [5.14, 1], [5.7, 1], [5.71, 0]]),
      rebuild: track(p, [[5.18, 0], [5.56, 1]]),
      rest,
      ...(rest > 0.6 ? { blink: 1 } : {}),
      nod: lookAt.nod + track(p, [[0.55, 0], [0.8, -0.12], [1, 0], [5.7, 0], [6, -0.42]]),
      size: p > 2.95 && p < 4.55 ? 0 : 1,
    })

    // 克隆体：从原牛身上走出来
    const land = CRATES.reduce((sum, c) => {
      const d = p - (c.from + 0.13)
      return sum + (d > 0 && d < 0.09 ? Math.sin((d / 0.09) * Math.PI) : 0)
    }, 0)
    const clonePose: Pose = {
      ...REST_POSE,
      ...idle(0.4),
      x: track(p, [[0.55, 0], [1, -6], [1.55, -6], [1.95, -1.5], [2.6, 0], [3.4, 0], [3.8, 0]]),
      z: track(p, [[0.55, 0], [1, 4.5], [1.55, 4.5], [1.95, 4], [2.6, 0]]),
      turn: FACING + track(p, [[0.55, 0.12], [1, 0.1], [1.55, 0.1], [1.95, -0.5], [2.45, -0.5], [2.8, -0.42], [3.5, -0.42], [3.9, 0]]),
      shared: track(p, [[0.5, 1], [2.45, 1], [2.75, 0]]),
      written: track(p, [[1.72, 0], [2.18, 1]]),
      stride: track(p, [[0.55, 0], [0.65, 0.9], [0.92, 0.9], [1, 0], [3.5, 0], [3.6, 0.6], [4.4, 0.6], [4.5, 0]]),
      phase: p * 26 + 1 + (p > 3.4 && p < 4.6 ? t * 2.2 : 0),
      squash: land,
      look: lookAt.look * 0.8,
      nod: lookAt.nod + track(p, [[1.72, 0], [1.95, 0.18], [2.3, 0.18], [2.5, 0]]) - land * 0.12,
      size: p > 0.52 && p < 4.62 ? track(p, [[4.45, 1], [4.62, 0]]) : 0,
    }
    this.clone.set(clonePose)

    // 货箱依次落到背上
    this.pack.visible = p > 2.55 && p < 4.62
    this.pack.position.set(clonePose.x, -land * 0.9, clonePose.z)
    this.pack.rotation.y = clonePose.turn
    this.pack.scale.setScalar(Math.max(clonePose.size, 0.001))
    this.crates.forEach((crate, i) => {
      const c = CRATES[i]
      const k = Math.min(1, Math.max(0, (p - c.from) / 0.14))
      crate.visible = k > 0
      const sway = Math.sin(t * 1.7 + 8) * 0.02
      crate.position.set(c.at[0], c.at[1] - 0.55 + (1 - k * k) * 24, c.at[2])
      crate.rotation.set(0, [0.03, -0.09, 0.14][i] + (1 - k) * 0.8, sway * (i + 1) * k * 0.4)
    })

    this.herd.forEach((cow, i) => {
      const h = HERD[i]
      const enter = track(p, [[3.42 + h.lag, 0], [3.82 + h.lag, 1]])
      const leave = track(p, [[4.42, 1], [4.62, 0]])
      cow.set({
        ...REST_POSE,
        ...idle(h.lag * 5 + 0.2),
        x: h.x + (1 - enter) * 10,
        z: h.z - (1 - enter) * 9,
        turn: FACING,
        written: 1,
        stride: 0.6,
        phase: p * 26 + i * 1.9 + t * 2.2,
        nod: Math.sin(t * 2.2 + i) * 0.05,
        size: enter > 0 ? leave * Math.min(1, enter * 3) : 0,
      })
    })

    this.aim(p)
  }

  isPortrait() {
    return this.width / this.height < 0.9
  }

  /** 镜头：宽屏把主体放在右侧给文字让位，竖屏放在下半部分。 */
  private aim(p: number) {
    const portrait = this.isPortrait()
    const dist = track(p, [[0, 46], [0.5, 50], [1, 77], [1.55, 77], [2, 57], [2.5, 57], [3, 57], [3.45, 57], [4, 112], [4.4, 112], [5, 54], [5.6, 54], [6, 52]])
    const lift = track(p, [[0, 0.2], [1, 0.34], [2, 0.2], [3, 0.17], [3.5, 0.2], [4, 0.6], [4.5, 0.5], [5, 0.36], [6, 0.24]])
    const orbit = track(p, [[0, 0], [1, 0.16], [2, -0.05], [3, 0.1], [4, 0.06], [5, -0.1], [6, 0.05]])
    const focusY = track(p, [[0, 5.6], [1, 5], [2, 5.4], [2.5, 5.4], [3, 7.6], [3.5, 7.6], [4, 4], [5, 5], [6, 4]])
    const focusX = track(p, [[1.6, 0], [2, 0.5], [2.6, 0], [3.5, 0], [4, 7], [4.5, 7], [4.8, 0]])
    const focusZ = track(p, [[3.5, 0], [4, -11], [4.5, -11], [4.8, 0]])
    const aspect = this.width / this.height
    const far = dist * (portrait ? (0.84 / aspect) * track(p, [[0, 1.25], [1, 1]]) : Math.max(1.06, 1.76 / aspect))
    const { camera } = this
    camera.position.set(
      focusX + Math.sin(orbit) * Math.cos(lift) * far,
      focusY + Math.sin(lift) * far,
      focusZ + Math.cos(orbit) * Math.cos(lift) * far,
    )
    camera.lookAt(focusX, focusY, focusZ)
    camera.aspect = this.width / this.height
    const dx = portrait ? 0 : -0.24 * this.width
    const dy = portrait ? track(p, [[0, -0.31], [1, -0.2]]) * this.height : 0
    camera.setViewOffset(this.width, this.height, dx, dy, this.width, this.height)

    this.key.target.position.set(focusX, 0, focusZ)
    this.key.position.set(focusX - 16, 46, focusZ + 24)
    const span = track(p, [[0, 20], [1, 26], [2, 22], [3, 26], [4, 48], [4.5, 48], [5, 26], [6, 20]])
    const cam = this.key.shadow.camera
    cam.left = cam.bottom = -span
    cam.right = cam.top = span
    cam.near = 1
    cam.far = 140
    cam.updateProjectionMatrix()
  }
}
