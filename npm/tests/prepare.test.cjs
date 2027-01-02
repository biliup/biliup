'use strict'

const assert = require('node:assert/strict')
const { execSync, spawnSync } = require('node:child_process')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const { test } = require('node:test')
const { pathToFileURL } = require('node:url')

const repoRoot = path.resolve(__dirname, '../..')
const prepareScriptPath = path.resolve(__dirname, '../scripts/prepare.mjs')
const prepareModuleUrl = pathToFileURL(prepareScriptPath).href
const renderToolsAssets = path.join(repoRoot, 'crates/biliup-cli/assets/render-tools')
const danmakuNotices = path.join(repoRoot, 'crates/danmaku-factory/THIRD-PARTY-NOTICES.txt')

function makeFakeBinary(format, arch) {
  const buf = Buffer.alloc(256)
  if (format === 'elf') {
    buf.writeUInt32BE(0x7f454c46, 0)
    const machine = { x86_64: 0x3e, aarch64: 0xb7, arm: 0x28 }[arch]
    buf.writeUInt16LE(machine, 18)
    return buf
  }
  if (format === 'macho') {
    buf.writeUInt32LE(0xfeedfacf, 0)
    const cpu = { x86_64: 0x01000007, arm64: 0x0100000c }[arch]
    buf.writeUInt32LE(cpu, 4)
    return buf
  }
  if (format === 'pe') {
    buf.write('MZ', 0, 'latin1')
    buf.writeUInt32LE(0x80, 0x3c)
    buf.write('PE\0\0', 0x80, 'latin1')
    const machine = { x86_64: 0x8664, arm64: 0xaa64 }[arch]
    buf.writeUInt16LE(machine, 0x84)
    return buf
  }
  throw new Error(`unsupported format ${format}`)
}

function createUnpackedRelease(unpackDir, tag, target, options = {}) {
  const {
    withRenderTools = true,
    fonts = ['NotoSansSC-Regular.otf', 'NotoEmoji.ttf'],
    withTopLevelNotices = true,
  } = options

  const archiveDir = path.join(unpackDir, `biliupR-${tag}-${target.build}`)
  fs.mkdirSync(archiveDir, { recursive: true })
  const exe = target.format === 'pe' ? 'biliup.exe' : 'biliup'
  fs.writeFileSync(path.join(archiveDir, exe), makeFakeBinary(target.format, target.arch))

  if (withRenderTools) {
    const destRenderTools = path.join(archiveDir, 'render-tools')
    fs.cpSync(renderToolsAssets, destRenderTools, {
      recursive: true,
      filter: (src) => !/\.(otf|ttf|ttc)$/i.test(src),
    })
    const fontsDir = path.join(destRenderTools, 'fonts')
    fs.mkdirSync(fontsDir, { recursive: true })
    for (const font of fonts) {
      fs.writeFileSync(path.join(fontsDir, font), `dummy-font-payload:${font}`)
    }
  }

  if (withTopLevelNotices) {
    fs.copyFileSync(danmakuNotices, path.join(archiveDir, 'THIRD-PARTY-NOTICES.txt'))
  }

  return archiveDir
}

test('stages render-tools fonts and license notices beside the binary for all target formats', async () => {
  const { TARGETS, RENDER_FONTS, stagePlatformPackage } = await import(prepareModuleUrl)
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'biliup-prepare-test-'))
  const outDir = path.join(tmp, 'dist')
  const tag = 'v1.3.8'
  const version = '1.3.8'

  try {
    for (const target of TARGETS) {
      const unpack = path.join(tmp, 'unpack', target.build)
      createUnpackedRelease(unpack, tag, target)
      stagePlatformPackage({
        unpack,
        tag,
        target,
        outDir,
        version,
        fail: (msg) => {
          throw new Error(msg)
        },
      })

      const pkgDir = path.join(outDir, target.dir)
      const exe = target.format === 'pe' ? 'biliup.exe' : 'biliup'
      const binPath = path.join(pkgDir, 'bin', exe)
      assert.equal(fs.existsSync(binPath), true, `missing binary ${binPath}`)

      // crates/biliup-cli/src/tools.rs resolves current_exe()?.parent()?.join("render-tools")
      const runtimeRenderTools = path.join(path.dirname(binPath), 'render-tools')
      for (const font of RENDER_FONTS) {
        const stagedFont = path.join(runtimeRenderTools, 'fonts', font)
        assert.equal(fs.existsSync(stagedFont), true, `missing font ${stagedFont}`)
        assert.equal(fs.readFileSync(stagedFont, 'utf8'), `dummy-font-payload:${font}`)
      }
      assert.equal(fs.existsSync(path.join(runtimeRenderTools, 'fonts', 'OFL.txt')), true)
      assert.equal(fs.existsSync(path.join(runtimeRenderTools, 'fonts', 'NotoEmoji-OFL.txt')), true)
      assert.equal(fs.existsSync(path.join(runtimeRenderTools, 'README.txt')), true)
      assert.equal(fs.existsSync(path.join(runtimeRenderTools, 'THIRD-PARTY-NOTICES.txt')), true)
      assert.equal(fs.existsSync(path.join(pkgDir, 'THIRD-PARTY-NOTICES.txt')), true)
      assert.equal(fs.existsSync(path.join(pkgDir, 'LICENSE')), true)
      assert.equal(JSON.parse(fs.readFileSync(path.join(pkgDir, 'package.json'), 'utf8')).version, version)
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('npm pack includes render-tools fonts and THIRD-PARTY-NOTICES.txt in platform tarball', async () => {
  const { TARGETS, stagePlatformPackage } = await import(prepareModuleUrl)
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'biliup-npm-pack-test-'))
  const outDir = path.join(tmp, 'dist')
  const tag = 'v1.3.8'
  const version = '1.3.8'

  try {
    for (const dir of ['linux-x64-gnu', 'win32-x64']) {
      const target = TARGETS.find((t) => t.dir === dir)
      const unpack = path.join(tmp, 'unpack', target.build)
      createUnpackedRelease(unpack, tag, target)
      stagePlatformPackage({
        unpack,
        tag,
        target,
        outDir,
        version,
        fail: (msg) => {
          throw new Error(msg)
        },
      })

      const pkgDir = path.join(outDir, target.dir)
      const [packReport] = JSON.parse(execSync('npm pack --dry-run --json', { cwd: pkgDir, encoding: 'utf8' }))
      const files = new Set(packReport.files.map((entry) => entry.path))
      const exe = target.format === 'pe' ? 'biliup.exe' : 'biliup'

      assert.equal(files.has('package.json'), true)
      assert.equal(files.has('LICENSE'), true)
      assert.equal(files.has('THIRD-PARTY-NOTICES.txt'), true)
      assert.equal(files.has(`bin/${exe}`), true)
      assert.equal(files.has('bin/render-tools/fonts/NotoSansSC-Regular.otf'), true)
      assert.equal(files.has('bin/render-tools/fonts/NotoEmoji.ttf'), true)
      assert.equal(files.has('bin/render-tools/fonts/OFL.txt'), true)
      assert.equal(files.has('bin/render-tools/fonts/NotoEmoji-OFL.txt'), true)
      assert.equal(files.has('bin/render-tools/README.txt'), true)
      assert.equal(files.has('bin/render-tools/THIRD-PARTY-NOTICES.txt'), true)
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('fails staging when render-tools or required fonts are missing', async () => {
  const { TARGETS, stagePlatformPackage } = await import(prepareModuleUrl)
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'biliup-prepare-missing-'))
  const target = TARGETS.find((t) => t.dir === 'win32-x64')
  const tag = 'v1.3.8'

  try {
    const noRenderTools = path.join(tmp, 'no-render-tools')
    createUnpackedRelease(noRenderTools, tag, target, { withRenderTools: false })
    assert.throws(
      () =>
        stagePlatformPackage({
          unpack: noRenderTools,
          tag,
          target,
          outDir: path.join(tmp, 'out-1'),
          version: '1.3.8',
          fail: (msg) => {
            throw new Error(msg)
          },
        }),
      /render-tools/,
    )

    const missingCjk = path.join(tmp, 'missing-cjk')
    createUnpackedRelease(missingCjk, tag, target, { fonts: ['NotoEmoji.ttf'] })
    assert.throws(
      () =>
        stagePlatformPackage({
          unpack: missingCjk,
          tag,
          target,
          outDir: path.join(tmp, 'out-2'),
          version: '1.3.8',
          fail: (msg) => {
            throw new Error(msg)
          },
        }),
      /NotoSansSC-Regular\.otf/,
    )

    const missingEmoji = path.join(tmp, 'missing-emoji')
    createUnpackedRelease(missingEmoji, tag, target, { fonts: ['NotoSansSC-Regular.otf'] })
    assert.throws(
      () =>
        stagePlatformPackage({
          unpack: missingEmoji,
          tag,
          target,
          outDir: path.join(tmp, 'out-3'),
          version: '1.3.8',
          fail: (msg) => {
            throw new Error(msg)
          },
        }),
      /NotoEmoji\.ttf/,
    )
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('allows archives without top-level THIRD-PARTY-NOTICES.txt while staging render-tools', async () => {
  const { TARGETS, stagePlatformPackage } = await import(prepareModuleUrl)
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'biliup-prepare-optional-notices-'))
  const target = TARGETS.find((t) => t.dir === 'linux-x64-gnu')
  const tag = 'v1.3.8'
  const outDir = path.join(tmp, 'dist')

  try {
    const unpack = path.join(tmp, 'unpack')
    createUnpackedRelease(unpack, tag, target, { withTopLevelNotices: false })
    stagePlatformPackage({
      unpack,
      tag,
      target,
      outDir,
      version: '1.3.8',
      fail: (msg) => {
        throw new Error(msg)
      },
    })

    const pkgDir = path.join(outDir, target.dir)
    assert.equal(fs.existsSync(path.join(pkgDir, 'THIRD-PARTY-NOTICES.txt')), false)
    assert.equal(fs.existsSync(path.join(pkgDir, 'bin/render-tools/fonts/NotoSansSC-Regular.otf')), true)
    assert.equal(fs.existsSync(path.join(pkgDir, 'bin/render-tools/fonts/NotoEmoji.ttf')), true)
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('SKILL.md install scripts copy render-tools and THIRD-PARTY-NOTICES.txt alongside biliup', () => {
  const skill = fs.readFileSync(path.join(repoRoot, 'SKILL.md'), 'utf8')
  const bashBlock = skill.match(/```bash\r?\n([\s\S]*?)```/)?.[1] ?? ''
  const psBlock = skill.match(/```powershell\r?\n([\s\S]*?)```/)?.[1] ?? ''

  assert.match(bashBlock, /cp -R "\$pkg_dir\/render-tools" "\$INSTALL_DIR\/render-tools"/)
  assert.match(bashBlock, /THIRD-PARTY-NOTICES\.txt.*"\$INSTALL_DIR\/THIRD-PARTY-NOTICES\.txt"/)
  assert.match(psBlock, /Join-Path \$InstallDir "render-tools"/)
  assert.match(psBlock, /Join-Path \$InstallDir "THIRD-PARTY-NOTICES\.txt"/)
})

test('prepare.mjs CLI entrypoint still validates --tag when executed directly', () => {
  const res = spawnSync(process.execPath, [prepareScriptPath, '--tag', 'not-a-semver-tag'], {
    encoding: 'utf8',
  })
  assert.equal(res.status, 1)
  assert.match(res.stderr, /--tag 必须是 vX\.Y\.Z 形式/)
})
