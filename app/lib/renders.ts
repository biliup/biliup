'use client'
import { API_BASE } from './api-streamer'
import { send } from './markers'

export interface DanmakuSettings {
  enabled: boolean; font: string; font_size: number; opacity: number; outline: number
  scroll_seconds: number; display_area: number; density: number; offset_ms: number
  segment_offsets: Record<string, number>
}
export type EffectType = 'mosaic' | 'blur' | 'smooth_blur' | 'solid' | 'image'
export interface MaskRegion {
  id: string; effect_type: EffectType; x: number; y: number; width: number; height: number
  strength: number; color: string; opacity: number; asset_id: number | null; lock_aspect: boolean
  intervals: { from_ms: number; to_ms: number }[]
}
export interface RenderRecipe { danmaku: DanmakuSettings; regions: MaskRegion[]; encoding?: EncoderConfig }
export interface RenderAsset { id: number; width: number; height: number; sha256: string; url: string }
export type VideoEncoder = 'auto' | 'libx264' | 'h264_nvenc' | 'h264_qsv' | 'h264_vaapi' | 'h264_amf'
export type RenderQuality = 'space_saver' | 'balanced' | 'high_quality'
export interface EncoderConfig { encoder: VideoEncoder; device: string | null; quality: RenderQuality }
const defaultEncoderConfig = (): EncoderConfig => ({ encoder: 'auto', device: null, quality: 'balanced' })
export interface RenderJob {
  id: number; session_id: number; clip_id: number | null
  view_session_id?: number; source_session_id?: number
  file_name?: string | null
  state: 'queued' | 'running' | 'ready' | 'failed' | 'cancelled'; phase: string; ratio: number | null
  error: string | null; output_bytes: number | null; duration_ms: number | null; created_at: number
  download_url: string | null
  requested_encoder?: VideoEncoder; requested_device?: string | null
  encoder?: string | null; encoder_device?: string | null; fallback_reason?: string | null
  fps?: number | null; speed?: number | null; processed_ms?: number | null; total_ms?: number | null
  started_at?: number | null; finished_at?: number | null; elapsed_ms: number; eta_ms?: number | null
  updated_at?: number; session_name?: string; session_title?: string
}
export const defaultRecipe = (): RenderRecipe => ({
  danmaku: { enabled: false, font: 'Noto Sans CJK SC', font_size: 38, opacity: 0.8, outline: 2,
    scroll_seconds: 12, display_area: 0.4, density: -1, offset_ms: 0, segment_offsets: {} }, regions: [],
  encoding: defaultEncoderConfig(),
})
export const recipeUrl = (session: number) => `/v1/sessions/${session}/render-recipe`
export const apiResourceUrl = (url: string) => url.startsWith('/v1/') ? API_BASE + url : url
export function isRenderJobActive(job: Pick<RenderJob, 'state'>): boolean {
  return job.state === 'queued' || job.state === 'running'
}
export function renderJobsPollInterval(
  data: { jobs: RenderJob[] } | undefined,
  error?: unknown
): number {
  if (error || !data || data.jobs.length === 0) return 0
  return data.jobs.some(isRenderJobActive) ? 2000 : 0
}
export function renderGpusPollInterval(
  data: { devices: unknown[] } | undefined,
  error?: unknown
): number {
  if (error || !data || data.devices.length === 0) return 0
  return 2000
}
export interface AssPreview { ass: string; font_urls: string[]; width: number; height: number; origin_ms: number; estimated_timing: boolean; comment_count: number }
export async function assPreview(session: number, recipe: RenderRecipe, from: number, to: number, signal: AbortSignal, canvasSegmentId?: number) {
  const res = await send(`/v1/sessions/${session}/render-preview`, { method: 'POST', signal,
    headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ recipe, from_ms: Math.round(from), to_ms: Math.round(to), canvas_segment_id: canvasSegmentId }) })
  return res.json() as Promise<AssPreview>
}
