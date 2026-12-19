import { editorPublicUrl } from '@/app/lib/editor/state/store/urls'

type AssModule = {default: typeof import('jassub').default}
let pending: { src: string; promise: Promise<AssModule> } | undefined

/** Keep the worker bundle separate from Next's module graph. */
export function loadAssRenderer(): Promise<AssModule> {
  const src = editorPublicUrl('/jassub/renderer.js')
  if (!pending || pending.src !== src) {
    const promise = new Promise<AssModule>((resolve, reject) => {
      const script = document.createElement('script')
      script.src = src
      const fail = (message: string) => {
        if (pending?.promise === promise) pending = undefined
        script.remove()
        reject(new Error(message))
      }
      script.onload = () => {
        const assModule = (globalThis as typeof globalThis & {BiliupASS?: AssModule}).BiliupASS
        if (assModule?.default) resolve(assModule)
        else fail('ASS 渲染器加载后不可用')
      }
      script.onerror = () => fail('ASS 渲染器文件加载失败，请重新构建前端静态资源')
      document.head.append(script)
    })
    pending = { src, promise }
  }
  return pending.promise
}
