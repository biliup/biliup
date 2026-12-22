import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { build } from 'esbuild'

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')

async function loadTsModule(relPath) {
  const entry = path.join(repoRoot, relPath)
  const stubPlugin = {
    name: 'stub-ui-deps',
    setup(b) {
      b.onResolve({ filter: /^(swr|react|next\/.*|@douyinfe\/semi-ui|@douyinfe\/semi-icons)$/ }, (args) => ({
        path: args.path,
        namespace: 'stub',
      }))
      b.onLoad({ filter: /.*/, namespace: 'stub' }, (args) => {
        if (args.path === 'swr') {
          return {
            contents: 'export default function useSWR() { return { data: undefined, error: undefined, isLoading: false } }\nexport async function mutate() {}',
            loader: 'js',
          }
        }
        return {
          contents: 'export const Toast = { warning() {}, error() {}, success() {} }; export default {};',
          loader: 'js',
        }
      })
    },
  }
  const result = await build({
    entryPoints: [entry],
    bundle: true,
    format: 'esm',
    platform: 'node',
    write: false,
    plugins: [stubPlugin],
    alias: {
      '@': repoRoot,
    },
  })
  const code = result.outputFiles[0].text
  return import(`data:text/javascript;base64,${Buffer.from(code).toString('base64')}`)
}

const cookieMod = await loadTsModule('app/lib/cookie-file.ts')
const toolsMod = await loadTsModule('app/lib/tools.ts')

const SAMPLE_BILI_LOGIN_JSON = JSON.stringify({
  cookie_info: {
    cookies: [
      { name: 'SESSDATA', value: 'secret_sess_123', domain: '.bilibili.com' },
      { name: 'bili_jct', value: 'csrf_456', domain: '.bilibili.com' },
      { name: 'DedeUserID', value: '10086', domain: '.bilibili.com' },
    ],
  },
  sso: ['https://passport.bilibili.com/api/v2/sso'],
  token_info: {
    access_token: 'tok_abc_123',
    expires_in: 15552000,
    mid: 10086,
    refresh_token: 'ref_xyz_789',
  },
  platform: 'BiliTV',
})

const SAMPLE_NETSCAPE = [
  '\uFEFF# Netscape HTTP Cookie File',
  '# This is a generated file!',
  '.bilibili.com\tTRUE\t/\tTRUE\t1893456000\tSESSDATA\tbili_sess',
  '#HttpOnly_.douyin.com\tTRUE\t/\tTRUE\t1893456000\t__ac_nonce\tnonce_1',
  '.douyin.com\tTRUE\t/\tTRUE\t1893456000\t__ac_signature\tsig_2',
  '.douyin.com\tTRUE\t/\tTRUE\t1893456000\tsessionid\tsid_3',
  '.douyin.com\tTRUE\t/\tTRUE\t1893456000\tnoise_key\tignored_noise',
  '.kuaishou.com\tTRUE\t/\tTRUE\t1893456000\tclient_key\tck1',
  '.kuaishou.com\tTRUE\t/\tTRUE\t1893456000\tkuaishou.live.bfb1s\tbfb1',
  '.kuaishou.com\tTRUE\t/\tTRUE\t1893456000\tkuaishou.live.web_st\tst1',
  '.kuaishou.com\tTRUE\t/\tTRUE\t1893456000\tkuaishou.live.web_ph\tph1',
  '.kuaishou.com\tTRUE\t/\tTRUE\t1893456000\tuserId\tu1',
  '.kuaishou.com\tTRUE\t/\tTRUE\t1893456000\textra_noise\tbad',
  '.twitch.tv\tTRUE\t/\tTRUE\t1893456000\tauth-token\ttwitch_tok_xyz',
  '.twitcasting.tv\tTRUE\t/\tTRUE\t1893456000\ttc_id\tid_abc',
  '.twitcasting.tv\tTRUE\t/\tTRUE\t1893456000\ttc_ss\tss_def',
  '.douyu.com\tTRUE\t/\tTRUE\t1893456000\tacf_uid\t999',
  '.douyu.com\tTRUE\t/\tTRUE\t1893456000\tacf_auth\tauth_dy',
  'passport.douyu.com\tFALSE\t/\tTRUE\t1893456000\tLTP0\tltp0_secret',
  'passport.douyu.com\tFALSE\t/\tTRUE\t1893456000\tdy_did\tdid_secret',
  '.youtube.com\tTRUE\t/\tTRUE\t1893456000\tSAPISID\tyt_sapi',
].join('\n')

test('VOD target preserves multi-line Netscape content, strips BOM, and converts flat JSON objects', () => {
  const netscape = cookieMod.parseCookieFileContent(SAMPLE_NETSCAPE, 'vod')
  assert.equal(netscape.format, 'netscape')
  assert.ok(netscape.value.includes('\n'), 'must preserve newlines for backend parse_cookie_content')
  assert.ok(!netscape.value.startsWith('\uFEFF'), 'must strip UTF-8 BOM')
  assert.ok(netscape.entryCount >= 18)

  const flatObj = cookieMod.parseCookieFileContent('{"SESSDATA":"abc","bili_jct":"def"}', 'vod')
  assert.equal(flatObj.format, 'json-object')
  assert.equal(flatObj.value, 'SESSDATA=abc; bili_jct=def')

  const bili = cookieMod.parseCookieFileContent(SAMPLE_BILI_LOGIN_JSON, 'vod')
  assert.equal(bili.format, 'biliup-login-json')
  assert.equal(bili.mid, 10086)
})

test('bilibili-login target validates LoginInfo strictly and rejects browser cookies.txt without echoing secrets', () => {
  const ok = cookieMod.parseCookieFileContent(`\uFEFF${SAMPLE_BILI_LOGIN_JSON}`, 'bilibili-login')
  assert.equal(ok.format, 'biliup-login-json')
  assert.equal(ok.mid, 10086)
  assert.ok(!ok.value.startsWith('\uFEFF'))

  assert.throws(
    () => cookieMod.parseCookieFileContent(SAMPLE_NETSCAPE, 'bilibili-login'),
    (err) => {
      assert.match(err.message, /biliup login/)
      assert.ok(!err.message.includes('bili_sess'), 'error must never echo secret cookie value')
      return true
    },
  )

  const missingToken = JSON.stringify({ cookie_info: { cookies: [{ name: 'SESSDATA', value: 'topsecret' }] } })
  assert.throws(
    () => cookieMod.parseCookieFileContent(missingToken, 'bilibili-login'),
    (err) => {
      assert.match(err.message, /token_info/)
      assert.ok(!err.message.includes('topsecret'))
      return true
    },
  )
})

test('platform extractors pick exact required fields for Douyin, Kuaishou, Twitch, TwitCasting, Bilibili, and Douyu', () => {
  const bili = cookieMod.parseCookieFileContent(SAMPLE_BILI_LOGIN_JSON, 'bilibili-header')
  assert.equal(bili.value, 'SESSDATA=secret_sess_123; bili_jct=csrf_456; DedeUserID=10086')

  const douyin = cookieMod.parseCookieFileContent(SAMPLE_NETSCAPE, 'douyin-header')
  assert.equal(douyin.value, '__ac_nonce=nonce_1;__ac_signature=sig_2;sessionid=sid_3;')
  assert.ok(!douyin.value.includes('noise_key'))

  const ks = cookieMod.parseCookieFileContent(SAMPLE_NETSCAPE, 'kuaishou-header')
  assert.equal(
    ks.value,
    'client_key=ck1;kuaishou.live.bfb1s=bfb1;kuaishou.live.web_st=st1;kuaishou.live.web_ph=ph1;userId=u1;',
  )
  assert.ok(!ks.value.includes('extra_noise'))

  const twitch = cookieMod.parseCookieFileContent(SAMPLE_NETSCAPE, 'twitch-token')
  assert.equal(twitch.value, 'twitch_tok_xyz')

  const bareToken = cookieMod.parseCookieFileContent('myBareTwitchToken12345', 'twitch-token')
  assert.equal(bareToken.value, 'myBareTwitchToken12345')

  const tc = cookieMod.parseCookieFileContent(SAMPLE_NETSCAPE, 'twitcasting-header')
  assert.equal(tc.value, 'tc_id=id_abc; tc_ss=ss_def')

  // Douyu converts Netscape with passport.douyu.com into compact JSON array so DouyuCookieKeeper separates LTP0/dy_did!
  const douyu = cookieMod.parseCookieFileContent(SAMPLE_NETSCAPE, 'douyu-cookie')
  const parsedDouyu = JSON.parse(douyu.value)
  assert.ok(Array.isArray(parsedDouyu))
  assert.ok(parsedDouyu.some((c) => c.domain === 'passport.douyu.com' && c.name === 'LTP0'))
  assert.ok(parsedDouyu.some((c) => c.domain === '.douyu.com' && c.name === 'acf_auth'))
  assert.ok(!parsedDouyu.some((c) => c.name === 'SESSDATA'))
})

test('youtube-netscape preserves Netscape files and converts browser JSON arrays to valid 7-column Netscape', () => {
  const fromNetscape = cookieMod.parseCookieFileContent(SAMPLE_NETSCAPE, 'youtube-netscape')
  assert.equal(fromNetscape.format, 'netscape')
  assert.ok(fromNetscape.value.endsWith('\n'))

  const browserJson = JSON.stringify([
    { name: 'SAPISID', value: 'yt_val', domain: '.youtube.com', path: '/', secure: true, httpOnly: true, expirationDate: 1900000000 },
    { name: 'UNRELATED', value: 'other', domain: '.example.com', path: '/' },
  ])
  const converted = cookieMod.parseCookieFileContent(browserJson, 'youtube-netscape')
  assert.ok(converted.value.startsWith('# Netscape HTTP Cookie File\n'))
  assert.ok(converted.value.includes('#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1900000000\tSAPISID\tyt_val'))
  assert.ok(!converted.value.includes('UNRELATED'))

  assert.throws(() => cookieMod.parseCookieFileContent(SAMPLE_BILI_LOGIN_JSON, 'youtube-netscape'))
})

test('readCookieFile enforces 1 MiB limit, non-empty check, and rejects binary NUL bytes', async () => {
  const bigFake = { size: cookieMod.MAX_COOKIE_FILE_BYTES + 1, text: async () => '' }
  await assert.rejects(() => cookieMod.readCookieFile(bigFake, 'vod'), /超过 1 MB/)

  const emptyFake = { size: 0, text: async () => '' }
  await assert.rejects(() => cookieMod.readCookieFile(emptyFake, 'vod'), /为空/)

  const binaryFake = { size: 16, text: async () => 'SESSDATA=abc\0def' }
  await assert.rejects(() => cookieMod.readCookieFile(binaryFake, 'vod'), /二进制/)
})

test('tools.ts gates strictly on capabilities with identical cross-platform behavior (no mobile special-casing)', () => {
  const sandboxed = toolsMod.normalizeToolsStatus({
    platform: 'ios',
    is_mobile: true,
    can_spawn_subprocesses: false,
    builtin_muxer: true,
    ffmpeg: { available: false, error: null },
  })
  assert.equal(sandboxed.is_mobile, true)
  assert.equal(sandboxed.can_spawn_subprocesses, false)
  assert.equal(sandboxed.capabilities.quick_clip, true)
  assert.equal(sandboxed.capabilities.precise_clip, false)
  assert.equal(sandboxed.capabilities.shell_hooks, false)

  const sandboxedReason = toolsMod.formatFfmpegUnavailableReason(sandboxed)
  assert.match(sandboxedReason, /外部 FFmpeg 子进程/)
  assert.match(sandboxedReason, /纯 Rust 引擎/)
  assert.ok(!sandboxedReason.includes('ffmpeg_path'), 'sandboxed reason must not tell user to set ffmpeg_path')
  assert.ok(!sandboxedReason.includes('移动端'), 'reason must not contain mobile-only phrasing')

  assert.equal(toolsMod.downloaderAvailability('mesio', sandboxed).disabled, false)
  assert.equal(toolsMod.downloaderAvailability('stream-gears', sandboxed).disabled, false)
  assert.equal(toolsMod.downloaderAvailability('streamlink', sandboxed).disabled, true)
  assert.equal(toolsMod.downloaderAvailability('yt-dlp', sandboxed).disabled, true)
  assert.equal(toolsMod.downloaderAvailability('ytarchive', sandboxed).disabled, true)
  assert.equal(toolsMod.downloaderAvailability('ffmpeg', sandboxed).disabled, true)
  assert.equal(toolsMod.downloaderAvailability('sync-downloader', sandboxed).disabled, true)

  const allDownloaders = [
    'mesio',
    'stream-gears',
    'streamlink',
    'yt-dlp',
    'ytarchive',
    'ffmpeg',
    'ffmpeg-internal',
    'ffmpeg-external',
    'sync-downloader',
  ]

  // Cross-platform parity when external tools are missing (same capabilities on android/linux/macos/windows)
  const missingExternal = {
    can_spawn_subprocesses: true,
    builtin_muxer: true,
    ffmpeg: { available: false, error: null },
    external: {
      yt_dlp: { available: false, fallback: 'native_vod' },
      ytarchive: { available: false, fallback: 'mesio' },
      streamlink: { available: false, fallback: 'mesio' },
      whisper_cli: { available: false, fallback: null },
      chromium: { available: false, fallback: null },
    },
  }
  const androidMissing = toolsMod.normalizeToolsStatus({ platform: 'android', is_mobile: true, ...missingExternal })
  const linuxMissing = toolsMod.normalizeToolsStatus({ platform: 'linux', is_mobile: false, ...missingExternal })
  const macosMissing = toolsMod.normalizeToolsStatus({ platform: 'macos', is_mobile: false, ...missingExternal })
  const windowsMissing = toolsMod.normalizeToolsStatus({ platform: 'windows', is_mobile: false, ...missingExternal })

  assert.equal(androidMissing.is_mobile, true)
  assert.equal(linuxMissing.is_mobile, false)
  assert.equal(androidMissing.capabilities.shell_hooks, true)

  for (const peer of [linuxMissing, macosMissing, windowsMissing]) {
    assert.deepEqual(androidMissing.capabilities, peer.capabilities)
    assert.equal(
      toolsMod.formatFfmpegUnavailableReason(androidMissing),
      toolsMod.formatFfmpegUnavailableReason(peer),
    )
    for (const dl of allDownloaders) {
      assert.deepEqual(
        toolsMod.downloaderAvailability(dl, androidMissing),
        toolsMod.downloaderAvailability(dl, peer),
        `downloaderAvailability(${dl}) must match across android and ${peer.platform}`,
      )
    }
  }
  assert.deepEqual(toolsMod.downloaderAvailability('streamlink', androidMissing), {
    disabled: false,
    suffix: '（未安装，将自动使用内置 Mesio）',
  })
  assert.deepEqual(toolsMod.downloaderAvailability('ytarchive', androidMissing), {
    disabled: false,
    suffix: '（未安装，将自动使用内置 Mesio）',
  })
  assert.deepEqual(toolsMod.downloaderAvailability('yt-dlp', androidMissing), {
    disabled: false,
    suffix: '（未安装，将自动使用内置纯 Rust 引擎）',
  })
  assert.deepEqual(toolsMod.downloaderAvailability('ffmpeg', androidMissing), {
    disabled: false,
    suffix: '（当前无 FFmpeg）',
  })

  // Cross-platform parity when external tools are available
  const allInstalled = {
    can_spawn_subprocesses: true,
    builtin_muxer: true,
    ffmpeg: { available: true, version: '8.1' },
    external: {
      yt_dlp: { available: true, fallback: 'native_vod' },
      ytarchive: { available: true, fallback: 'mesio' },
      streamlink: { available: true, fallback: 'mesio' },
      whisper_cli: { available: true, fallback: null },
      chromium: { available: true, fallback: null },
    },
  }
  const androidReady = toolsMod.normalizeToolsStatus({ platform: 'android', is_mobile: true, ...allInstalled })
  const linuxReady = toolsMod.normalizeToolsStatus({ platform: 'linux', is_mobile: false, ...allInstalled })
  assert.deepEqual(androidReady.capabilities, linuxReady.capabilities)
  assert.equal(androidReady.capabilities.precise_clip, true)
  assert.equal(androidReady.capabilities.shell_hooks, true)
  for (const dl of allDownloaders) {
    assert.deepEqual(toolsMod.downloaderAvailability(dl, androidReady), { disabled: false, suffix: '' })
    assert.deepEqual(
      toolsMod.downloaderAvailability(dl, androidReady),
      toolsMod.downloaderAvailability(dl, linuxReady),
    )
  }
})

test('Req #3 regression guard: PageHeader and FormPage have no description prop and no secondary page passes header subtitles', () => {
  const pageHeaderSrc = fs.readFileSync(path.join(repoRoot, 'app/(app)/components/PageHeader.tsx'), 'utf8')
  const formPageSrc = fs.readFileSync(path.join(repoRoot, 'app/ui/shell/FormPage.tsx'), 'utf8')
  assert.ok(!/\bdescription\??:/.test(pageHeaderSrc), 'PageHeader must not accept description prop')
  assert.ok(!/\bdescription\??:/.test(formPageSrc), 'FormPage must not accept description prop')

  for (const rel of [
    'app/(app)/downloads/page.tsx',
    'app/(app)/upload-manager/add/page.tsx',
    'app/(app)/upload-manager/edit/page.tsx',
    'app/(app)/nodes/FleetConfigEditor.tsx',
    'app/(app)/nodes/FleetTemplateEditor.tsx',
    'app/ui/LiveView.tsx',
  ]) {
    const src = fs.readFileSync(path.join(repoRoot, rel), 'utf8')
    assert.ok(
      !/<(?:PageHeader|FormPage)\b[^>]*\bdescription=/.test(src),
      `${rel} must not pass description to PageHeader/FormPage`,
    )
  }
})
