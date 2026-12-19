import assert from 'node:assert/strict'
import { mkdtemp, rm, rmdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = fileURLToPath(new URL('../../', import.meta.url))
const directory = await mkdtemp(join(tmpdir(), 'biliup-pr77-test-'))
const bundle = join(directory, 'pr77-bundle.mjs')

after(async () => {
  await rm(bundle, { force: true })
  await rmdir(directory).catch(() => {})
})

await build({
  absWorkingDir: root,
  stdin: {
    contents: `
      export { planTextCut } from './app/lib/editor/core/text/transcript/textCut'
      export { beatWords, beatWordLines } from './app/lib/editor/agent/motion'
      export { LAYOUT_RULES } from './app/lib/editor/core/checks/layoutCheck'
      export { TEXT_RULES } from './app/lib/editor/core/checks/rules/text'
      export { checkContext } from './app/lib/editor/core/checks/context'
    `,
    resolveDir: root,
  },
  bundle: true,
  format: 'esm',
  platform: 'node',
  outfile: bundle,
})

const { planTextCut, beatWords, beatWordLines, LAYOUT_RULES, TEXT_RULES, checkContext } =
  await import(pathToFileURL(bundle))

function makeSpeechProject() {
  return {
    format: 1,
    name: 'Transcript Filler Test',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [
      {
        id: 'm1',
        name: 'talk.mp4',
        path: 'talk.mp4',
        kind: 'video',
        probe: { width: 1920, height: 1080, fps: 30, frames: 300, hasAudio: true },
      },
    ],
    tracks: [
      {
        id: 't-main',
        name: 'Main',
        kind: 'video',
        role: 'main',
        items: [
          {
            id: 'c1',
            type: 'clip',
            media: 'm1',
            in: 0,
            duration: 300,
          },
        ],
      },
    ],
  }
}

test('V3-P2-18: planTextCut recognises Chinese and regional language tags without bogus unsupported-language warnings', () => {
  const project = makeSpeechProject()
  const zhWords = [
    { text: '大家好，', start: 0.2, end: 0.8 },
    { text: '呃，', start: 1.2, end: 1.6 },
    { text: '今天开始直播。', start: 2.0, end: 3.2 },
  ]

  for (const language of ['zh', 'zh-CN', 'zh-TW', 'ZH_Hans']) {
    const plan = planTextCut(
      project,
      'm1',
      { language, seconds: 4.0, words: zhWords },
      { fillers: true }
    )
    assert.ok(!('problem' in plan), `Expected valid cut plan for ${language}`)
    assert.equal(plan.cuts.length, 1)
    assert.equal(plan.cuts[0].fillers, 1)
    assert.ok(
      !plan.notes.some(note => note.includes('Fillers are only recognised')),
      `Unexpected language warning for ${language}: ${plan.notes.join('; ')}`
    )
  }

  // Regional English and Polish BCP-47 tags also normalise cleanly without warning:
  const enPlan = planTextCut(
    project,
    'm1',
    {
      language: 'en-US',
      seconds: 4.0,
      words: [
        { text: 'Hello', start: 0.2, end: 0.7 },
        { text: 'um', start: 1.1, end: 1.5 },
        { text: 'everyone', start: 1.9, end: 2.6 },
      ],
    },
    { fillers: true }
  )
  assert.ok(!('problem' in enPlan))
  assert.equal(enPlan.cuts.length, 1)
  assert.ok(!enPlan.notes.some(note => note.includes('Fillers are only recognised')))

  // Unsupported languages still emit an accurate note listing English, Polish and Chinese:
  const jaPlan = planTextCut(
    project,
    'm1',
    {
      language: 'ja',
      seconds: 3.0,
      words: [{ text: 'こんにちは', start: 0.2, end: 1.2 }],
    },
    { fillers: true }
  )
  assert.ok(!('problem' in jaPlan))
  assert.ok(
    jaPlan.notes.some(note =>
      note.includes('Fillers are only recognised in English, Polish and Chinese (this transcript is ja).')
    )
  )
})

test('V3-P2-18: beatWords extracts CJK and Unicode quoted dialogue across ASCII, curly, and corner quotes', () => {
  assert.deepEqual(
    beatWords({
      title: '开场大字“立即开播”与「全场最佳」',
      entry: '弹入『第一视角』，副标题 "高能名场面"',
      exit: '切出‘下期再见’',
    }),
    ['立即开播', '全场最佳', '第一视角', '高能名场面']
  )

  // Single-character CJK headline words and single-quoted CJK phrases work while contractions & pure punctuation are ignored:
  assert.deepEqual(
    beatWords({
      title: "don't clip contractions, show “冲” and '马上开始'，然后 \"---\" 与 「……」",
      entry: 'Polish "Zażółć gęślą" and mixed 「60帧超清」',
    }),
    ['冲', '马上开始', 'Zażółć gęślą', '60帧超清']
  )

  const lines = beatWordLines([{ start: 0, end: 3, title: '主标题「立即开播」' }])
  assert.equal(lines.length, 2)
  assert.match(lines[1], /beat 1 \(0 s to 3 s\): "立即开播"/)
})

function makeTextProject(textItem) {
  return {
    format: 1,
    name: 'Layout Anchor Check',
    canvas: { width: 1920, height: 1080, fps: 30, background: '#000000' },
    media: [],
    tracks: [
      {
        id: 't-text',
        name: 'Subtitles',
        kind: 'text',
        items: [
          {
            id: 'sub-1',
            type: 'text',
            start: 0,
            duration: 90,
            ...textItem,
          },
        ],
      },
    ],
  }
}

const offCanvasRule = LAYOUT_RULES.find(rule => rule.id === 'layout-off-canvas')
const textEdgeRule = TEXT_RULES.find(rule => rule.id === 'text-edge')

test('V3-P2-18: bottom-anchored multi-line subtitles near the bottom safe margin are not false-flagged as off-canvas', () => {
  // Mirrors captionAt(): transform.y = 1010 is the bottom edge on a 1080p canvas, growing upward across 3 lines (~180 px tall)
  const project = makeTextProject({
    text: '第一行字幕内容\n第二行字幕内容\n第三行字幕内容',
    anchor: 'bottom',
    style: { size: 48, lineHeight: 1.25, align: 'center' },
    transform: { x: 260, y: 1010, w: 1400 },
  })
  const ctx = checkContext(project)

  assert.deepEqual(offCanvasRule.check(ctx), [])
  assert.deepEqual(textEdgeRule.check(ctx), [])
})

test('V3-P2-18: bottom-anchored text overflowing upward past the top edge is detected accurately, while top-anchored keeps downward bounds', () => {
  // Bottom-anchored at y = 70 with 3 lines (3 * 48 * 1.25 = 180 px) => top = -110 (< -2), bottom = 70
  const topOverflowProject = makeTextProject({
    text: '顶部溢出第一行\n顶部溢出第二行\n顶部溢出第三行',
    anchor: 'bottom',
    style: { size: 48, lineHeight: 1.25, align: 'center' },
    transform: { x: 260, y: 70, w: 1400 },
  })
  const topCtx = checkContext(topOverflowProject)
  const offTop = offCanvasRule.check(topCtx)
  const edgeTop = textEdgeRule.check(topCtx)
  assert.equal(offTop.length, 1)
  assert.match(offTop[0].message, /runs off the top edge/)
  assert.equal(edgeTop.length, 1)
  assert.match(edgeTop[0].message, /top edge/)

  // Top-anchored (default) at y = 1010 with 3 lines (180 px) => top = 1010, bottom = 1190 (> 1082)
  const bottomOverflowProject = makeTextProject({
    text: '底部溢出第一行\n底部溢出第二行\n底部溢出第三行',
    style: { size: 48, lineHeight: 1.25, align: 'center' },
    transform: { x: 260, y: 1010, w: 1400 },
  })
  const bottomCtx = checkContext(bottomOverflowProject)
  const offBottom = offCanvasRule.check(bottomCtx)
  const edgeBottom = textEdgeRule.check(bottomCtx)
  assert.equal(offBottom.length, 1)
  assert.match(offBottom[0].message, /runs off the bottom edge/)
  assert.equal(edgeBottom.length, 1)
  assert.match(edgeBottom[0].message, /bottom edge/)

  // Center-anchored vertical semantics: centred at y = 540 stays inside; y = 30 with height 120 overflows top (-30)
  const centerOkCtx = checkContext(
    makeTextProject({
      text: '居中第一行\n居中第二行',
      anchor: 'center',
      style: { size: 48, lineHeight: 1.25, align: 'center' },
      transform: { x: 260, y: 540, w: 1400 },
    })
  )
  assert.deepEqual(offCanvasRule.check(centerOkCtx), [])
  assert.deepEqual(textEdgeRule.check(centerOkCtx), [])

  const centerTopCtx = checkContext(
    makeTextProject({
      text: '居中偏上第一行\n居中偏上第二行',
      anchor: 'center',
      style: { size: 48, lineHeight: 1.25, align: 'center' },
      transform: { x: 260, y: 30, w: 1400 },
    })
  )
  assert.equal(offCanvasRule.check(centerTopCtx).length, 1)
  assert.match(offCanvasRule.check(centerTopCtx)[0].message, /top edge/)
})
