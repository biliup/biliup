'use strict'

const assert = require('node:assert/strict')
const { spawn } = require('node:child_process')
const { once } = require('node:events')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const { test } = require('node:test')

const launcher = path.resolve(__dirname, '../biliup/bin/biliup.js')

function run(...args) {
  return spawn(process.execPath, [launcher, ...args], {
    env: { ...process.env, BILIUP_BINARY_PATH: process.execPath },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
}

test('preserves arguments, output and the binary exit status', async () => {
  const child = run('-e', 'console.log(process.argv[1]);process.exit(37)', 'argument with spaces')
  const output = []
  child.stdout.on('data', (data) => output.push(data))
  const [code, signal] = await once(child, 'exit')
  assert.equal(code, 37)
  assert.equal(signal, null)
  assert.equal(Buffer.concat(output).toString(), 'argument with spaces\n')
})

async function runLinuxLibcProbe({
  arch = 'x64',
  lddContent = null,
  reportMode = 'undefined-process-report',
  existingPaths = [],
  dirEntries = {},
  packages = ['@biliup/linux-x64-gnu', '@biliup/linux-x64-musl', '@biliup/linux-arm64-gnu'],
}) {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'biliup-libc-probe-'))
  const fakeModules = path.join(tmp, 'node_modules')
  const preload = path.join(tmp, 'preload.cjs')

  try {
    for (const pkgName of packages) {
      const pkgDir = path.join(fakeModules, ...pkgName.split('/'))
      fs.mkdirSync(path.join(pkgDir, 'bin'), { recursive: true })
      fs.writeFileSync(
        path.join(pkgDir, 'package.json'),
        JSON.stringify({ name: pkgName, version: '1.3.8' }),
      )
      fs.writeFileSync(path.join(pkgDir, 'bin', 'biliup'), '#!/bin/sh\n')
    }

    const configJson = JSON.stringify({
      arch,
      lddContent,
      reportMode,
      existingPaths,
      dirEntries,
      fakeModules,
    })

    fs.writeFileSync(
      preload,
      `'use strict'
const childProcess = require('node:child_process')
const { EventEmitter } = require('node:events')
const fs = require('node:fs')
const Module = require('node:module')
const path = require('node:path')

const cfg = ${configJson}

Object.defineProperty(process, 'platform', { value: 'linux', configurable: true })
Object.defineProperty(process, 'arch', { value: cfg.arch, configurable: true })

const origReadFileSync = fs.readFileSync.bind(fs)
fs.readFileSync = function (file, ...rest) {
  if (file === '/usr/bin/ldd') {
    if (typeof cfg.lddContent === 'string') return cfg.lddContent
    const err = new Error('ENOENT: no such file or directory, open /usr/bin/ldd')
    err.code = 'ENOENT'
    throw err
  }
  return origReadFileSync(file, ...rest)
}

const existingSet = new Set(cfg.existingPaths)
const origExistsSync = fs.existsSync.bind(fs)
fs.existsSync = function (file) {
  if (
    file === '/etc/alpine-release' ||
    file === '/lib' ||
    file === '/usr/lib' ||
    String(file).startsWith('/lib/') ||
    String(file).startsWith('/usr/lib/')
  ) {
    return existingSet.has(file)
  }
  return origExistsSync(file)
}

const origReaddirSync = fs.readdirSync.bind(fs)
fs.readdirSync = function (dir, ...rest) {
  if (dir === '/lib' || dir === '/usr/lib') {
    if (Object.prototype.hasOwnProperty.call(cfg.dirEntries, dir)) {
      return cfg.dirEntries[dir]
    }
    const err = new Error('ENOENT: no such file or directory, scandir ' + dir)
    err.code = 'ENOENT'
    throw err
  }
  return origReaddirSync(dir, ...rest)
}

if (cfg.reportMode === 'glibc') {
  Object.defineProperty(process, 'report', {
    value: {
      excludeNetwork: false,
      getReport: () => ({
        header: { reportVersion: 3, osName: 'Linux', glibcVersionRuntime: '2.39' },
      }),
    },
    configurable: true,
  })
} else if (cfg.reportMode === 'musl') {
  Object.defineProperty(process, 'report', {
    value: {
      excludeNetwork: false,
      getReport: () => ({
        header: { reportVersion: 3, osName: 'Linux', nodejsVersion: process.version },
      }),
    },
    configurable: true,
  })
} else if (cfg.reportMode === 'undefined-process-report') {
  Object.defineProperty(process, 'report', { value: undefined, configurable: true })
} else if (cfg.reportMode === 'undefined-report-return') {
  Object.defineProperty(process, 'report', {
    value: { excludeNetwork: false, getReport: () => undefined },
    configurable: true,
  })
} else if (cfg.reportMode === 'missing-header') {
  Object.defineProperty(process, 'report', {
    value: { excludeNetwork: false, getReport: () => ({}) },
    configurable: true,
  })
} else if (cfg.reportMode === 'throwing-report') {
  Object.defineProperty(process, 'report', {
    value: {
      getReport: () => {
        throw new Error('report disabled')
      },
    },
    configurable: true,
  })
}

const origResolveFilename = Module._resolveFilename
Module._resolveFilename = function (request, parent, isMain, options) {
  if (request.startsWith('@biliup/')) {
    const candidate = path.join(cfg.fakeModules, ...request.split('/'))
    if (origExistsSync(candidate)) return candidate
    const err = new Error("Cannot find module '" + request + "'")
    err.code = 'MODULE_NOT_FOUND'
    throw err
  }
  return origResolveFilename.call(this, request, parent, isMain, options)
}

childProcess.spawn = function (binPath) {
  const rel = path.relative(cfg.fakeModules, binPath).split(path.sep).join('/')
  process.stdout.write(rel + '\\n')
  const fakeChild = new EventEmitter()
  fakeChild.kill = () => true
  process.nextTick(() => fakeChild.emit('exit', 0, null))
  return fakeChild
}
`,
    )

    const env = { ...process.env }
    delete env.BILIUP_BINARY_PATH
    const child = spawn(process.execPath, ['--require', preload, launcher, '--version'], {
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    const stdout = []
    const stderr = []
    child.stdout.on('data', (chunk) => stdout.push(chunk))
    child.stderr.on('data', (chunk) => stderr.push(chunk))
    const [code] = await once(child, 'exit')
    return {
      code,
      stdout: Buffer.concat(stdout).toString().trim(),
      stderr: Buffer.concat(stderr).toString().trim(),
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
}

test('detects glibc and musl accurately from process.report when ldd is absent', async () => {
  const glibcX64 = await runLinuxLibcProbe({ arch: 'x64', reportMode: 'glibc' })
  assert.equal(glibcX64.code, 0)
  assert.equal(glibcX64.stdout, '@biliup/linux-x64-gnu/bin/biliup')

  const glibcArm64 = await runLinuxLibcProbe({ arch: 'arm64', reportMode: 'glibc' })
  assert.equal(glibcArm64.code, 0)
  assert.equal(glibcArm64.stdout, '@biliup/linux-arm64-gnu/bin/biliup')

  const muslX64 = await runLinuxLibcProbe({ arch: 'x64', reportMode: 'musl' })
  assert.equal(muslX64.code, 0)
  assert.equal(muslX64.stdout, '@biliup/linux-x64-musl/bin/biliup')
})

test('defaults to glibc in minimal Linux containers without ldd, process.report, or musl loader', async () => {
  for (const reportMode of [
    'undefined-process-report',
    'undefined-report-return',
    'missing-header',
    'throwing-report',
  ]) {
    const x64 = await runLinuxLibcProbe({
      arch: 'x64',
      reportMode,
      dirEntries: { '/lib': ['x86_64-linux-gnu'], '/usr/lib': ['libc.so.6'] },
    })
    assert.equal(x64.code, 0, `expected exit 0 on x64 for ${reportMode}: ${x64.stderr}`)
    assert.equal(x64.stdout, '@biliup/linux-x64-gnu/bin/biliup')

    const arm64 = await runLinuxLibcProbe({
      arch: 'arm64',
      reportMode,
      dirEntries: { '/lib': ['aarch64-linux-gnu'] },
    })
    assert.equal(arm64.code, 0, `expected exit 0 on arm64 for ${reportMode}: ${arm64.stderr}`)
    assert.equal(arm64.stdout, '@biliup/linux-arm64-gnu/bin/biliup')
  }
})

test('detects musl via dynamic linker or alpine-release when ldd and process.report are absent', async () => {
  const byLoaderPath = await runLinuxLibcProbe({
    arch: 'x64',
    reportMode: 'undefined-process-report',
    existingPaths: ['/lib/ld-musl-x86_64.so.1'],
  })
  assert.equal(byLoaderPath.code, 0)
  assert.equal(byLoaderPath.stdout, '@biliup/linux-x64-musl/bin/biliup')

  const byUsrLibScan = await runLinuxLibcProbe({
    arch: 'x64',
    reportMode: 'undefined-report-return',
    dirEntries: { '/usr/lib': ['ld-musl-x86_64.so.1'] },
  })
  assert.equal(byUsrLibScan.code, 0)
  assert.equal(byUsrLibScan.stdout, '@biliup/linux-x64-musl/bin/biliup')

  const byAlpineRelease = await runLinuxLibcProbe({
    arch: 'x64',
    reportMode: 'throwing-report',
    existingPaths: ['/etc/alpine-release'],
  })
  assert.equal(byAlpineRelease.code, 0)
  assert.equal(byAlpineRelease.stdout, '@biliup/linux-x64-musl/bin/biliup')
})

test('reports a missing binary as a normal failure', async () => {
  const child = spawn(process.execPath, [launcher], {
    env: { ...process.env, BILIUP_BINARY_PATH: path.join(os.tmpdir(), 'biliup-missing-binary') },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  const errors = []
  child.stderr.on('data', (data) => errors.push(data))
  const [code] = await once(child, 'exit')
  assert.equal(code, 1)
  assert.match(Buffer.concat(errors).toString(), /ENOENT/)
})

test('forwards termination to the binary and waits for graceful shutdown', {
  skip: process.platform === 'win32',
  timeout: 10000,
}, async () => {
  for (const forwardedSignal of ['SIGTERM', 'SIGINT']) {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'biliup-launcher-'))
    const marker = path.join(tmp, 'stopped')
    const child = run('-e', `
      process.on(${JSON.stringify(forwardedSignal)}, () => {
        setTimeout(() => { require('fs').writeFileSync(process.argv[1], 'flushed');process.exit(0) }, 100)
      })
      console.log('ready')
      setInterval(() => {}, 1000)
    `, marker)
    try {
      await once(child.stdout, 'data')
      const exited = once(child, 'exit')
      child.kill(forwardedSignal)
      const [code, signal] = await exited
      assert.equal(code, 0)
      assert.equal(signal, null)
      assert.equal(fs.readFileSync(marker, 'utf8'), 'flushed')
    } finally {
      child.kill('SIGKILL')
      fs.rmSync(tmp, { recursive: true, force: true })
    }
  }
})

test('preserves a binary termination signal', { skip: process.platform === 'win32' }, async () => {
  const child = run('-e', "process.kill(process.pid, 'SIGTERM')")
  const [code, signal] = await once(child, 'exit')
  assert.equal(code, null)
  assert.equal(signal, 'SIGTERM')
})

test('on win32, swallows SIGINT without force-killing the binary and waits for graceful shutdown', {
  timeout: 10000,
}, async () => {
  for (const expectedExitCode of [0, 130]) {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'biliup-launcher-win32-'))
    const preload = path.join(tmp, 'preload.cjs')
    const childScript = path.join(tmp, 'child.cjs')
    const marker = path.join(tmp, 'stopped')

    fs.writeFileSync(preload, `'use strict'
const childProcess = require('node:child_process')
if (process.platform !== 'win32') {
  Object.defineProperty(process, 'platform', { value: 'win32', configurable: true })
}
const origSpawn = childProcess.spawn
const killCalls = []
childProcess.spawn = function (...args) {
  const child = origSpawn.apply(this, args)
  const origKill = child.kill.bind(child)
  child.kill = function (sig) {
    killCalls.push(sig ?? null)
    return origKill(sig)
  }
  return child
}
process.on('message', (msg) => {
  if (msg === 'ctrl-c') {
    const listeners = process.listenerCount('SIGINT')
    process.emit('SIGINT', 'SIGINT')
    process.send({ listeners, killCalls }, () => {
      process.disconnect()
    })
  }
})
`)

    fs.writeFileSync(childScript, `'use strict'
const fs = require('node:fs')
const marker = process.argv[2]
const code = Number(process.argv[3])
process.stdin.setEncoding('utf8')
process.stdin.on('data', (chunk) => {
  if (chunk.includes('ctrl-c')) {
    setTimeout(() => {
      fs.writeFileSync(marker, 'flushed-gracefully')
      process.exit(code)
    }, 150)
  }
})
console.log('ready')
setInterval(() => {}, 1000)
`)

    const wrapper = spawn(
      process.execPath,
      ['--require', preload, launcher, childScript, marker, String(expectedExitCode)],
      {
        env: { ...process.env, BILIUP_BINARY_PATH: process.execPath },
        stdio: ['pipe', 'pipe', 'pipe', 'ipc'],
      },
    )

    try {
      await once(wrapper.stdout, 'data')
      const reportPromise = once(wrapper, 'message')
      const exitPromise = once(wrapper, 'exit')
      wrapper.send('ctrl-c')
      wrapper.stdin.write('ctrl-c\n')

      const [report] = await reportPromise
      assert.equal(report.listeners, 1, 'launcher must register a SIGINT handler so Windows CTRL_C_EVENT does not kill Node early')
      assert.deepEqual(report.killCalls, [], 'launcher must not call child.kill(SIGINT) on win32')

      const [code, signal] = await exitPromise
      assert.equal(code, expectedExitCode)
      assert.equal(signal, null)
      assert.equal(fs.readFileSync(marker, 'utf8'), 'flushed-gracefully')
    } finally {
      if (wrapper.exitCode === null) wrapper.kill('SIGKILL')
      fs.rmSync(tmp, { recursive: true, force: true })
    }
  }
})
