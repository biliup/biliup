import { applyEdit, createSession, EditConflict, EditError } from '@/app/lib/editor/core/timeline/apply-ops'
import { validateOps } from '@/app/lib/editor/core/timeline/validate'
import type { Edit, Media, Op, Project, Session, Track } from '@/app/lib/editor/core/timeline/types'
import { editorProblems } from './project'
import {withLinkedAudio} from './core/timeline/arrange/retime'

export interface EditorHistory {
  current: Session
  undo: Project[]
  redo: Project[]
}

const PROJECT_FIELDS = ['name', 'canvas', 'theme', 'scenes', 'markers', 'sections', 'master', 'checks'] as const
const MOTION_BLUR_FIELDS = ['on', 'samples', 'shutter'] as const
const MEDIA_SET_FIELDS = ['path', 'name', 'probe', 'source'] as const
const TRACK_SET_FIELDS = ['name', 'locked', 'hidden', 'mixer'] as const

const sameValue = (a: unknown, b: unknown): boolean => JSON.stringify(a) === JSON.stringify(b)

function stripTrackItems(track: Track): Omit<Track, 'items'> {
  const { items: _items, ...rest } = structuredClone(track)
  return rest
}

/**
 * Schema-compliant ops describing a snapshot restore (for session.log and conflict/manual-edit tracking),
 * without stuffing structural keys (format, media, tracks) into update_project.set.
 */
export function projectRestoreOps(from: Project, target: Project): Op[] {
  const ops: Op[] = []
  const targetTrackById = new Map(target.tracks.map((t, index) => [t.id, { track: t, index }]))
  const survivingFromTracks = from.tracks.filter(t => {
    const match = targetTrackById.get(t.id)
    return !!match && match.track.kind === t.kind && match.track.role === t.role
  })
  const survivingTargetIds = target.tracks.filter(t => survivingFromTracks.some(ft => ft.id === t.id)).map(t => t.id)
  const tracksReordered = survivingFromTracks.some((t, idx) => t.id !== survivingTargetIds[idx])
  const keptTrackIds = tracksReordered ? new Set<string>() : new Set(survivingFromTracks.map(t => t.id))

  const targetItemLoc = new Map<string, { trackId: string; item: Track['items'][number] }>()
  for (const track of target.tracks) {
    for (const item of track.items) targetItemLoc.set(item.id, { trackId: track.id, item })
  }

  const keptItemIds = new Set<string>()
  for (const fromTrack of from.tracks) {
    if (!keptTrackIds.has(fromTrack.id)) {
      for (const item of fromTrack.items) ops.push({ op: 'delete_item', item: item.id })
      ops.push({ op: 'delete_track', track: fromTrack.id })
      continue
    }
    const targetTrack = targetTrackById.get(fromTrack.id)!.track
    if (fromTrack.role === 'main') {
      const sameOrder = fromTrack.items.length === targetTrack.items.length
        && fromTrack.items.every((it, i) => it.id === targetTrack.items[i]?.id && it.type === targetTrack.items[i]?.type)
      if (!sameOrder) {
        for (const item of fromTrack.items) ops.push({ op: 'delete_item', item: item.id })
        continue
      }
    }
    for (const item of fromTrack.items) {
      const found = targetItemLoc.get(item.id)
      if (!found || found.trackId !== fromTrack.id || found.item.type !== item.type) {
        ops.push({ op: 'delete_item', item: item.id })
      } else {
        keptItemIds.add(item.id)
      }
    }
  }

  const fromMediaById = new Map(from.media.map(m => [m.id, m]))
  const targetMediaById = new Map(target.media.map(m => [m.id, m]))
  const mediaToDelete: string[] = []
  const mediaToReadd: Media[] = []

  for (const media of from.media) {
    const next = targetMediaById.get(media.id)
    if (!next) {
      mediaToDelete.push(media.id)
    } else if (next.kind !== media.kind) {
      mediaToDelete.push(media.id)
      mediaToReadd.push(next)
    } else if (!sameValue(media, next)) {
      const set: Record<string, unknown> = {}
      for (const k of MEDIA_SET_FIELDS) {
        if (!sameValue(media[k], next[k])) set[k] = next[k] === undefined ? null : structuredClone(next[k])
      }
      if (Object.keys(set).length) ops.push({ op: 'update_media', media: media.id, set })
    }
  }
  for (const media of target.media) {
    if (!fromMediaById.has(media.id)) ops.push({ op: 'add_media', media: structuredClone(media) })
  }

  const fromTrackById = new Map(from.tracks.map(t => [t.id, t]))
  const fromItemById = new Map(from.tracks.flatMap(t => t.items.map(i => [i.id, i] as const)))

  target.tracks.forEach((track, trackIndex) => {
    if (!keptTrackIds.has(track.id)) {
      ops.push({ op: 'add_track', track: stripTrackItems(track), index: trackIndex })
    } else {
      const prevTrack = fromTrackById.get(track.id)!
      const set: Record<string, unknown> = {}
      for (const k of TRACK_SET_FIELDS) {
        if (!sameValue(prevTrack[k], track[k])) set[k] = track[k] === undefined ? null : structuredClone(track[k])
      }
      if (Object.keys(set).length) ops.push({ op: 'update_track', track: track.id, set })
    }

    track.items.forEach((item, itemIndex) => {
      if (!keptItemIds.has(item.id)) {
        ops.push({
          op: 'insert_item',
          track: track.id,
          ...(track.role === 'main' ? { index: itemIndex } : {}),
          item: structuredClone(item),
        })
        return
      }
      const prevItem = fromItemById.get(item.id)!
      if (sameValue(prevItem, item)) return
      const set: Record<string, unknown> = {}
      const keys = new Set([...Object.keys(prevItem), ...Object.keys(item)])
      keys.delete('id')
      for (const k of keys) {
        const pv = (prevItem as unknown as Record<string, unknown>)[k]
        const nv = (item as unknown as Record<string, unknown>)[k]
        if (!sameValue(pv, nv)) set[k] = nv === undefined ? null : structuredClone(nv)
      }
      if ((item.duration !== prevItem.duration || item.speed !== prevItem.speed) && !Object.hasOwn(set, 'effects')) {
        set.effects = item.effects === undefined ? null : structuredClone(item.effects)
      }
      if (Object.keys(set).length) ops.push({ op: 'update_item', item: item.id, set })
    })
  })

  for (const id of mediaToDelete) ops.push({ op: 'delete_media', media: id })
  for (const media of mediaToReadd) ops.push({ op: 'add_media', media: structuredClone(media) })

  const projectSet: Record<string, unknown> = {}
  for (const k of PROJECT_FIELDS) {
    if (!sameValue(from[k], target[k]) || (target[k] === undefined && Object.hasOwn(from, k))) {
      projectSet[k] = target[k] === undefined ? null : structuredClone(target[k])
    }
  }
  if (!sameValue(from.motionBlur, target.motionBlur) || (target.motionBlur === undefined && Object.hasOwn(from, 'motionBlur'))) {
    if (!target.motionBlur) {
      if (from.motionBlur !== undefined || Object.hasOwn(from, 'motionBlur')) projectSet.motionBlur = null
    } else {
      const blurSet: Record<string, unknown> = {}
      for (const k of MOTION_BLUR_FIELDS) {
        if (target.motionBlur[k] === undefined) {
          if (from.motionBlur?.[k] !== undefined || (from.motionBlur && Object.hasOwn(from.motionBlur, k))) blurSet[k] = null
        } else if (from.motionBlur?.[k] !== target.motionBlur[k]) {
          blurSet[k] = target.motionBlur[k]
        }
      }
      if (Object.keys(blurSet).length) projectSet.motionBlur = blurSet
    }
  }
  if (Object.keys(projectSet).length) ops.push({ op: 'update_project', set: projectSet })

  return ops
}

export function createHistory(project: Project): EditorHistory {
  const problems = editorProblems(project)
  if (problems.length) throw new EditError('工程数据无效', problems)
  return { current: createSession(project), undo: [], redo: [] }
}

/** Manual and model edits use the same atomic validator and revision/conflict checks. */
export function editHistory(history: EditorHistory, edit: Edit): EditorHistory {
  if (edit.baseRevision !== undefined && (!Number.isSafeInteger(edit.baseRevision) || edit.baseRevision < 0 || edit.baseRevision > history.current.revision)) {
    throw new EditError('编辑版本号无效')
  }
  if (edit.actor === 'agent' && edit.baseRevision !== history.current.revision) {
    throw new EditConflict(['project'])
  }
  const problems = validateOps(edit.ops)
  if (problems.length) throw new EditError('编辑操作无效', problems)
  const current = applyEdit(history.current, {...edit,ops:withLinkedAudio(history.current.project,edit.ops)}, editorProblems)
  return { ...history, current, undo: [...history.undo, history.current.project], redo: [] }
}

function restore(history: EditorHistory, direction: 'undo' | 'redo'): EditorHistory {
  const stack = history[direction]
  const target = stack.at(-1)
  if (!target) return history
  const project = structuredClone(target)
  const problems = editorProblems(project)
  if (problems.length) throw new EditError('工程数据无效', problems)
  const ops = projectRestoreOps(history.current.project, project)
  if (ops.length) {
    const opProblems = validateOps(ops)
    if (opProblems.length) throw new EditError('编辑操作无效', opProblems)
  }
  // Keep revisions monotonic: an AI request started before undo must remain stale afterwards.
  const revision = history.current.revision + 1
  const summary = direction === 'undo' ? '撤销' : '重做'
  const log = ops.length
    ? [...history.current.log, { revision, at: new Date().toISOString(), actor: 'user' as const, ops, summary }]
    : history.current.log
  const current: Session = { project, revision, log }
  return { ...history, current,
    undo: direction === 'undo' ? stack.slice(0, -1) : [...history.undo, history.current.project],
    redo: direction === 'redo' ? stack.slice(0, -1) : [...history.redo, history.current.project],
  }
}

export const undoHistory = (history: EditorHistory) => restore(history, 'undo')
export const redoHistory = (history: EditorHistory) => restore(history, 'redo')
