import type { LiveStreamerEntity } from './api-streamer'
import { formListToHookStep, hookStepListToForm } from './postprocessor'
import type { FleetRoom, RoomInput } from './use-fleet'

const ROOM_KEYS = [
  'url',
  'remark',
  'filename_prefix',
  'time_range',
  'format',
  'override',
  'preprocessor',
  'segment_processor',
  'downloaded_processor',
  'opt_args',
  'excluded_keywords',
] as const

/** 录制表单（与本机「直播管理」共用 `StreamerEditor`）的值 → 房间 */
export function roomFromForm(values: Record<string, any>): RoomInput {
  const room: Record<string, unknown> = {}
  for (const key of ROOM_KEYS) room[key] = values[key] ?? null
  room.postprocessor = values.postprocessor ? formListToHookStep(values.postprocessor) : null
  room.template_id = values.upload_streamers_id ?? null
  room.required_labels = Array.isArray(values.required_labels) ? values.required_labels : []
  return room as unknown as RoomInput
}

/**
 * 录制表单的值 → 本机 `/v1/streamers` 的整行：以当前行打底，保留表单之外的列。
 * Semi Form 会丢掉清空的输入框，清空的文件名模板要显式写成 null，否则会被旧值顶回去。
 */
export function streamerFromForm(entity: LiveStreamerEntity | undefined, values: Record<string, any>) {
  const payload: Record<string, any> = { ...entity, ...values, filename_prefix: values.filename_prefix ?? null }
  delete payload.status
  delete payload.statusTag
  delete payload.upload_status
  return payload
}

export function roomToForm(room: FleetRoom) {
  return {
    ...room,
    upload_streamers_id: room.template_id ?? undefined,
    postprocessor: room.postprocessor ? hookStepListToForm(room.postprocessor) : room.postprocessor,
  } as any
}

