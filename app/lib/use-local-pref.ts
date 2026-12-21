'use client'
import { useCallback, useSyncExternalStore } from 'react'
import { readStorageValue, subscribeStorageKey, writeStorageValue } from './utils'

/**
 * 记在 localStorage 里的界面偏好（同屏路数、弹幕开关等），复用 `utils` 的统一订阅式存储
 * （兼具配额满时的内存兜底与跨标签页 `storage` 事件同步）。
 */
function useParsedPref<T>(key: string, parse: (raw: string | null) => T, serialize: (v: T) => string, fallback: T): [T, (v: T) => void] {
  const subscribe = useCallback((onChange: () => void) => subscribeStorageKey(key, onChange), [key])
  const value = useSyncExternalStore(subscribe, () => parse(readStorageValue(key)), () => fallback)
  return [value, (v: T) => writeStorageValue(key, serialize(v))]
}

/** 布尔偏好。 */
export function useBoolPref(key: string, fallback: boolean): [boolean, (v: boolean) => void] {
  return useParsedPref(key, (raw) => (raw === null ? fallback : raw === '1'), (v) => (v ? '1' : '0'), fallback)
}

/** 只接受给定候选值的字符串偏好（档位一类的枚举）。 */
export function useEnumPref<T extends string>(key: string, options: readonly T[], fallback: T): [T, (v: T) => void] {
  return useParsedPref(key, (raw) => (options.includes(raw as T) ? (raw as T) : fallback), (v) => v, fallback)
}

/** 任意文本偏好；没存过时是 `fallback`。 */
export function useTextPref(key: string, fallback = ''): [string, (v: string) => void] {
  return useParsedPref(key, (raw) => raw ?? fallback, (v) => v, fallback)
}

/** 只接受给定候选值的数字偏好。 */
export function useChoicePref(key: string, options: number[], fallback: number): [number, (v: number) => void] {
  return useParsedPref(
    key,
    (raw) => {
      const n = Number(raw)
      return options.includes(n) ? n : fallback
    },
    String,
    fallback
  )
}
