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
