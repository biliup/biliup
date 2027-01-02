'use client'

import React, { useRef, useState } from 'react'
import { Button, Toast } from '@douyinfe/semi-ui'
import type { ButtonProps } from '@douyinfe/semi-ui/lib/es/button'
import { FolderOpen } from 'lucide-react'
import { readCookieFile, type CookieParseResult, type CookieTarget } from '@/app/lib/cookie-file'
import { useIsMobile } from '@/app/lib/useIsMobile'

export interface CookieFilePickerButtonProps {
  target: CookieTarget
  onParsed: (result: CookieParseResult, fileName: string) => void | Promise<void>
  label?: string
  accept?: string
  disabled?: boolean
  loading?: boolean
  size?: ButtonProps['size']
  theme?: ButtonProps['theme']
  type?: ButtonProps['type']
  block?: boolean
  className?: string
  style?: React.CSSProperties
  /** 默认在导入成功后不弹默认 Toast（由调用方决定），传 true 可自动按 summary 提示 */
  notifySuccess?: boolean
}

const DEFAULT_ACCEPT = '.txt,.json,text/plain,application/json'

/**
 * 跨端（Android / iOS / 桌面浏览器）从文件管理器选择 Cookie 文件的通用按钮。
 *
 * 兼容要点：
 * - `<input type="file">` 采用视觉隐藏而非 `display: none`，规避严格 WebKit 忽略编程点击的问题；
 * - 点击按钮时**同步**调用 `input.value = ''; input.click()`，确保 iOS WKWebView 视为有效用户手势并直接唤起系统「文件」App；
 * - Android 端 `MainActivity.kt` 会为文本/JSON 类型自动切换 `ACTION_OPEN_DOCUMENT`（全类型过滤）避免厂商文件管理器灰置 `.json`/`.cookie`；
 * - 显式指定 `htmlType="button"`，放进 Semi `<Form>` 内部也不会误触发表单提交。
 */
export default function CookieFilePickerButton({
  target,
  onParsed,
  label = '从文件选择',
  accept = DEFAULT_ACCEPT,
  disabled = false,
  loading = false,
  size,
  theme = 'light',
  type = 'primary',
  block = false,
  className,
  style,
  notifySuccess = false,
}: CookieFilePickerButtonProps) {
  const inputRef = useRef<HTMLInputElement>(null)
  const [reading, setReading] = useState(false)
  const isMobile = useIsMobile()
  const busy = loading || reading

  const handleClick = () => {
    if (disabled || busy) return
    const input = inputRef.current
    if (!input) return
    input.value = ''
    input.click()
  }

  const handleChange = async (event: React.ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0]
    event.target.value = ''
    if (!file) return
    setReading(true)
    try {
      const parsed = await readCookieFile(file, target)
      await onParsed(parsed, file.name)
      if (parsed.warning) {
        Toast.warning({ content: parsed.warning, duration: 5 })
      } else if (notifySuccess) {
        Toast.success({ content: `${parsed.summary}（${file.name}）` })
      }
    } catch (err) {
      const message = err instanceof Error && err.message ? err.message : '读取 Cookie 文件失败'
      Toast.error({ content: message, duration: 5 })
    } finally {
      setReading(false)
    }
  }

  const resolvedSize = size ?? (isMobile ? 'default' : 'small')

  return (
    <>
      <input
        ref={inputRef}
        type="file"
        accept={accept}
        tabIndex={-1}
        aria-hidden="true"
        disabled={disabled || busy}
        style={{
          position: 'fixed',
          left: -9999,
          top: 0,
          width: 1,
          height: 1,
          opacity: 0,
          pointerEvents: 'none',
        }}
        onChange={(e) => {
          void handleChange(e)
        }}
      />
      <Button
        htmlType="button"
        size={resolvedSize}
        theme={theme}
        type={type}
        block={block}
        loading={busy}
        disabled={disabled}
        icon={<FolderOpen size={15} strokeWidth={1.75} aria-hidden="true" />}
        onClick={handleClick}
        className={className}
        style={{
          minHeight: isMobile ? 40 : undefined,
          ...style,
        }}
      >
        {label}
      </Button>
    </>
  )
}
