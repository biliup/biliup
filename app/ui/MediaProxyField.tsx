'use client'

import React from 'react'
import { Input, Select, withField } from '@douyinfe/semi-ui'

export type MediaProxyValue = string | null | undefined

export function validateMediaProxy(value: unknown): string {
  if (value == null) return ''
  if (typeof value === 'string') {
    try {
      const url = new URL(value)
      if (['http:', 'https:'].includes(url.protocol) && url.hostname &&
          !url.username && !url.password && url.pathname === '/' && !url.href.includes('?') &&
          !url.href.includes('#')) return ''
    } catch {
      // Show the same error for malformed URLs and unsupported endpoint options.
    }
  }
  return '请输入 HTTP(S) 代理地址，仅包含主机和可选端口'
}

function MediaProxyInput({ value, onChange, onBlur, disabled, id, 'aria-labelledby': labelId }: {
  value?: MediaProxyValue
  onChange?: (value: MediaProxyValue) => void
  onBlur?: (event: React.FocusEvent) => void
  disabled?: boolean
  id?: string
  'aria-labelledby'?: string
}) {
  const mode = value === undefined ? 'inherit' : value === null ? 'system' : 'custom'
  return (
    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
      <Select
        id={id}
        aria-labelledby={labelId}
        value={mode}
        disabled={disabled}
        onBlur={onBlur}
        style={{ flex: '1 1 180px' }}
        optionList={[
          { value: 'inherit', label: '跟随全局设置' },
          { value: 'system', label: '使用系统代理设置' },
          { value: 'custom', label: '自定义代理' },
        ]}
        onChange={next => onChange?.(next === 'inherit' ? undefined : next === 'system' ? null : '')}
      />
      {mode === 'custom' && (
        <Input
          aria-label="媒体代理地址"
          placeholder="http://proxy.example:3128"
          value={value ?? ''}
          disabled={disabled}
          onChange={onChange}
          onBlur={onBlur}
          style={{ flex: '2 1 230px' }}
        />
      )}
    </div>
  )
}

export const MediaProxyField = withField(MediaProxyInput)
