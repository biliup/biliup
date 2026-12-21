import { existsSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { extname, join, relative } from 'node:path'
import { fileURLToPath } from 'node:url'
import { brotliCompressSync, constants as zlibConstants } from 'node:zlib'

const root = fileURLToPath(new URL('../', import.meta.url))
const outDir = join(root, 'out')

// Public example configs are linked from GitHub docs; the WebUI never serves them.
const UNUSED_PUBLIC_FILES = ['config.yaml', 'config.toml']

// Extensions already tightly compressed at the container/codec level.
const SKIP_EXTENSIONS = new Set([
  '.br',
  '.gz',
  '.m4a',
  '.mp3',
  '.mp4',
  '.woff2',
  '.png',
  '.jpg',
  '.jpeg',
  '.webp',
  '.gif',
  '.avif',
])

const TEXT_EXTENSIONS = new Set([
  '.js',
  '.mjs',
  '.cjs',
  '.css',
  '.html',
  '.txt',
  '.svg',
  '.json',
  '.xml',
  '.md',
  '.csv',
  '.map',
])

const MIN_SAVINGS_BYTES = 64

function collectFiles(dir, out = []) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name)
    if (entry.isDirectory()) {
      collectFiles(full, out)
    } else if (entry.isFile()) {
      out.push(full)
    }
  }
  return out
}

if (!existsSync(outDir)) {
  throw new Error(`SPA output directory not found: ${outDir}`)
}

for (const unused of UNUSED_PUBLIC_FILES) {
  rmSync(join(outDir, unused), { force: true })
}

let compressedCount = 0
let rawBytesTotal = 0
let finalBytesTotal = 0

for (const file of collectFiles(outDir)) {
  const ext = extname(file).toLowerCase()
  const raw = readFileSync(file)
  rawBytesTotal += raw.length

  if (SKIP_EXTENSIONS.has(ext)) {
    finalBytesTotal += raw.length
    continue
  }

  const mode = TEXT_EXTENSIONS.has(ext)
    ? zlibConstants.BROTLI_MODE_TEXT
    : zlibConstants.BROTLI_MODE_GENERIC
  const compressed = brotliCompressSync(raw, {
    params: {
      [zlibConstants.BROTLI_PARAM_MODE]: mode,
      [zlibConstants.BROTLI_PARAM_QUALITY]: 11,
      [zlibConstants.BROTLI_PARAM_SIZE_HINT]: raw.length,
    },
  })

  if (compressed.length + MIN_SAVINGS_BYTES <= raw.length) {
    writeFileSync(`${file}.br`, compressed)
    rmSync(file)
    compressedCount += 1
    finalBytesTotal += compressed.length
  } else {
    finalBytesTotal += raw.length
  }
}

const saved = rawBytesTotal - finalBytesTotal
const mib = bytes => (bytes / (1024 * 1024)).toFixed(2)
console.log(
  `[compress-spa] ${compressedCount} files compressed in ${relative(root, outDir)}/: ` +
    `${mib(rawBytesTotal)} MiB -> ${mib(finalBytesTotal)} MiB (saved ${mib(saved)} MiB)`
)
