// Minimal ISO/IEC 18004 QR Code encoder (Versions 1-6, Error Correction Level M, Byte mode).

interface VersionSpec {
  version: number
  size: number
  dataBytes: number
  ecPerBlock: number
  blocks: number
  align: number[]
}

// Level M specifications for versions 1 through 6 (supports up to 106 UTF-8 bytes).
const VERSIONS: VersionSpec[] = [
  { version: 1, size: 21, dataBytes: 16, ecPerBlock: 10, blocks: 1, align: [] },
  { version: 2, size: 25, dataBytes: 28, ecPerBlock: 16, blocks: 1, align: [6, 18] },
  { version: 3, size: 29, dataBytes: 44, ecPerBlock: 26, blocks: 1, align: [6, 22] },
  { version: 4, size: 33, dataBytes: 64, ecPerBlock: 18, blocks: 2, align: [6, 26] },
  { version: 5, size: 37, dataBytes: 86, ecPerBlock: 24, blocks: 2, align: [6, 30] },
  { version: 6, size: 41, dataBytes: 108, ecPerBlock: 16, blocks: 4, align: [6, 34] },
]

// GF(256) with primitive polynomial 0x11d
const GF_EXP = new Uint8Array(512)
const GF_LOG = new Uint8Array(256)
{
  let x = 1
  for (let i = 0; i < 255; i++) {
    GF_EXP[i] = x
    GF_LOG[x] = i
    x <<= 1
    if (x & 0x100) x ^= 0x11d
  }
  for (let i = 255; i < 512; i++) GF_EXP[i] = GF_EXP[i - 255]
}

function gfMul(a: number, b: number): number {
  return a === 0 || b === 0 ? 0 : GF_EXP[GF_LOG[a] + GF_LOG[b]]
}

function rsGenerator(degree: number): Uint8Array {
  let poly = new Uint8Array([1])
  for (let i = 0; i < degree; i++) {
    const next = new Uint8Array(poly.length + 1)
    const factor = GF_EXP[i]
    for (let j = 0; j < poly.length; j++) {
      next[j] ^= poly[j]
      next[j + 1] ^= gfMul(poly[j], factor)
    }
    poly = next
  }
  return poly
}

function rsRemainder(data: Uint8Array, ecLen: number): Uint8Array {
  const gen = rsGenerator(ecLen)
  const rem = new Uint8Array(ecLen)
  for (const byte of data) {
    const factor = byte ^ rem[0]
    for (let i = 0; i < ecLen - 1; i++) rem[i] = rem[i + 1]
    rem[ecLen - 1] = 0
    for (let i = 0; i < ecLen; i++) rem[i] ^= gfMul(gen[i + 1], factor)
  }
  return rem
}

function encodeData(bytes: Uint8Array, spec: VersionSpec): Uint8Array {
  const bits: number[] = []
  const push = (val: number, len: number) => {
    for (let i = len - 1; i >= 0; i--) bits.push((val >>> i) & 1)
  }
  // Byte mode indicator (0100) + 8-bit character count (for versions 1-9)
  push(0b0100, 4)
  push(bytes.length, 8)
  for (const b of bytes) push(b, 8)

  const totalBits = spec.dataBytes * 8
  const term = Math.min(4, totalBits - bits.length)
  for (let i = 0; i < term; i++) bits.push(0)
  while (bits.length % 8 !== 0) bits.push(0)

  const out = new Uint8Array(spec.dataBytes)
  for (let i = 0; i < bits.length / 8; i++) {
    let b = 0
    for (let j = 0; j < 8; j++) b = (b << 1) | bits[i * 8 + j]
    out[i] = b
  }
  const pads = [0xec, 0x11]
  for (let i = bits.length / 8, p = 0; i < spec.dataBytes; i++, p ^= 1) {
    out[i] = pads[p]
  }
  return out
}

function buildCodewords(data: Uint8Array, spec: VersionSpec): Uint8Array {
  const blockDataLen = Math.floor(spec.dataBytes / spec.blocks)
  const dataBlocks: Uint8Array[] = []
  const ecBlocks: Uint8Array[] = []
  let offset = 0
  for (let b = 0; b < spec.blocks; b++) {
    const slice = data.subarray(offset, offset + blockDataLen)
    offset += blockDataLen
    dataBlocks.push(slice)
    ecBlocks.push(rsRemainder(slice, spec.ecPerBlock))
  }
  const result = new Uint8Array(spec.dataBytes + spec.ecPerBlock * spec.blocks)
  let pos = 0
  for (let i = 0; i < blockDataLen; i++) {
    for (let b = 0; b < spec.blocks; b++) result[pos++] = dataBlocks[b][i]
  }
  for (let i = 0; i < spec.ecPerBlock; i++) {
    for (let b = 0; b < spec.blocks; b++) result[pos++] = ecBlocks[b][i]
  }
  return result
}

function formatBits(mask: number): number {
  // EC Level M = 00
  const data = (0b00 << 3) | (mask & 7)
  let rem = data << 10
  for (let i = 14; i >= 10; i--) {
    if ((rem >>> i) & 1) rem ^= 0b10100110111 << (i - 10)
  }
  return ((data << 10) | rem) ^ 0b101010000010010
}

function placeFunctions(size: number, spec: VersionSpec): { modules: Int8Array; isFunc: Uint8Array } {
  const modules = new Int8Array(size * size)
  const isFunc = new Uint8Array(size * size)
  const set = (r: number, c: number, dark: boolean) => {
    if (r < 0 || c < 0 || r >= size || c >= size) return
    const idx = r * size + c
    modules[idx] = dark ? 1 : 0
    isFunc[idx] = 1
  }

  // Finder patterns + separators
  const finder = (tr: number, tc: number) => {
    for (let dr = -1; dr <= 7; dr++) {
      for (let dc = -1; dc <= 7; dc++) {
        const dark = dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6
          && (dr === 0 || dr === 6 || dc === 0 || dc === 6 || (dr >= 2 && dr <= 4 && dc >= 2 && dc <= 4))
        set(tr + dr, tc + dc, dark)
      }
    }
  }
  finder(0, 0)
  finder(0, size - 7)
  finder(size - 7, 0)

  // Timing patterns
  for (let i = 8; i < size - 8; i++) {
    set(6, i, i % 2 === 0)
    set(i, 6, i % 2 === 0)
  }

  // Alignment patterns
  for (const r of spec.align) {
    for (const c of spec.align) {
      if (isFunc[r * size + c]) continue
      for (let dr = -2; dr <= 2; dr++) {
        for (let dc = -2; dc <= 2; dc++) {
          const dark = Math.max(Math.abs(dr), Math.abs(dc)) !== 1
          set(r + dr, c + dc, dark)
        }
      }
    }
  }

  // Dark module + reserve format info areas
  set(size - 8, 8, true)
  for (let i = 0; i <= 8; i++) {
    if (i !== 6) {
      isFunc[8 * size + i] = 1
      isFunc[i * size + 8] = 1
    }
  }
  for (let i = size - 8; i < size; i++) {
    isFunc[8 * size + i] = 1
    isFunc[i * size + 8] = 1
  }
  return { modules, isFunc }
}

function writeFormat(modules: Int8Array, size: number, mask: number) {
  const bits = formatBits(mask)
  const bit = (i: number) => ((bits >>> i) & 1)
  // Top-left around finder
  const coords1: [number, number][] = [
    [8, 0], [8, 1], [8, 2], [8, 3], [8, 4], [8, 5], [8, 7], [8, 8],
    [7, 8], [5, 8], [4, 8], [3, 8], [2, 8], [1, 8], [0, 8],
  ]
  for (let i = 0; i < 15; i++) {
    const [r, c] = coords1[i]
    modules[r * size + c] = bit(14 - i)
  }
  // Bottom-left and top-right
  for (let i = 0; i < 7; i++) {
    modules[(size - 1 - i) * size + 8] = bit(14 - i)
  }
  for (let i = 0; i < 8; i++) {
    modules[8 * size + (size - 8 + i)] = bit(7 - i)
  }
}

function maskBit(mask: number, r: number, c: number): boolean {
  switch (mask) {
    case 0: return (r + c) % 2 === 0
    case 1: return r % 2 === 0
    case 2: return c % 3 === 0
    case 3: return (r + c) % 3 === 0
    case 4: return (Math.floor(r / 2) + Math.floor(c / 3)) % 2 === 0
    case 5: return ((r * c) % 2) + ((r * c) % 3) === 0
    case 6: return (((r * c) % 2) + ((r * c) % 3)) % 2 === 0
    default: return (((r + c) % 2) + ((r * c) % 3)) % 2 === 0
  }
}

function penalty(modules: Int8Array, size: number): number {
  let score = 0
  // Rule 1: runs of 5+ same color
  for (let r = 0; r < size; r++) {
    let runR = 1
    let runC = 1
    for (let c = 1; c < size; c++) {
      if (modules[r * size + c] === modules[r * size + c - 1]) runR++
      else {
        if (runR >= 5) score += 3 + (runR - 5)
        runR = 1
      }
      if (modules[c * size + r] === modules[(c - 1) * size + r]) runC++
      else {
        if (runC >= 5) score += 3 + (runC - 5)
        runC = 1
      }
    }
    if (runR >= 5) score += 3 + (runR - 5)
    if (runC >= 5) score += 3 + (runC - 5)
  }
  // Rule 2: 2x2 blocks
  for (let r = 0; r < size - 1; r++) {
    for (let c = 0; c < size - 1; c++) {
      const v = modules[r * size + c]
      if (v === modules[r * size + c + 1] && v === modules[(r + 1) * size + c] && v === modules[(r + 1) * size + c + 1]) {
        score += 3
      }
    }
  }
  // Rule 4: dark ratio balance
  let dark = 0
  for (const m of modules) dark += m
  const k = Math.floor(Math.abs(dark * 20 - size * size * 10) / (size * size))
  score += k * 10
  return score
}

export interface QrMatrix {
  size: number
  modules: Int8Array
}

export function encodeQr(text: string): QrMatrix | null {
  const bytes = new TextEncoder().encode(text)
  const spec = VERSIONS.find(v => bytes.length <= v.dataBytes - 2)
  if (!spec) return null

  const codewords = buildCodewords(encodeData(bytes, spec), spec)
  const { size } = spec
  const { modules: base, isFunc } = placeFunctions(size, spec)

  // Place data bits in zigzag columns right-to-left
  let bitIndex = 0
  const totalBits = codewords.length * 8
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5
    const upward = ((right + 1) & 2) === 0
    for (let step = 0; step < size; step++) {
      const r = upward ? size - 1 - step : step
      for (let dx = 0; dx < 2; dx++) {
        const c = right - dx
        const idx = r * size + c
        if (isFunc[idx]) continue
        let dark = 0
        if (bitIndex < totalBits) {
          dark = (codewords[bitIndex >>> 3] >>> (7 - (bitIndex & 7))) & 1
          bitIndex++
        }
        base[idx] = dark
      }
    }
  }

  let bestModules = new Int8Array(base)
  let bestScore = Number.POSITIVE_INFINITY
  for (let mask = 0; mask < 8; mask++) {
    const candidate = new Int8Array(base)
    for (let r = 0; r < size; r++) {
      for (let c = 0; c < size; c++) {
        const idx = r * size + c
        if (!isFunc[idx] && maskBit(mask, r, c)) candidate[idx] ^= 1
      }
    }
    writeFormat(candidate, size, mask)
    const s = penalty(candidate, size)
    if (s < bestScore) {
      bestScore = s
      bestModules = candidate
    }
  }

  return { size, modules: bestModules }
}

export function qrSvgPath(matrix: QrMatrix): string {
  const { size, modules } = matrix
  const parts: string[] = []
  for (let r = 0; r < size; r++) {
    let c = 0
    while (c < size) {
      if (!modules[r * size + c]) {
        c++
        continue
      }
      const start = c
      while (c < size && modules[r * size + c]) c++
      parts.push(`M${start} ${r}h${c - start}v1h${start - c}z`)
    }
  }
  return parts.join('')
}
