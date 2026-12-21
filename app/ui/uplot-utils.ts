import uPlot from 'uplot'

export function seriesMax(u: uPlot, startSeries = 1): number {
  let max = 0
  for (let i = startSeries; i < u.data.length; i++) {
    for (const v of u.data[i] ?? []) {
      if (v !== null && v !== undefined && v > max) max = v
    }
  }
  return max
}

export function rollingXRange(windowSec: number) {
  return (u: uPlot): uPlot.Range.MinMax => {
    const xs = u.data[0]
    const end = xs && xs.length > 0 ? xs[xs.length - 1] : Date.now() / 1000
    return [end - windowSec, end]
  }
}

export function positionCursorReadout(
  u: uPlot,
  readout: HTMLSpanElement,
  text: string,
  includePlotLeft = false
) {
  const dpr = window.devicePixelRatio || 1
  const maxLeft = Math.max(0, u.bbox.width / dpr - readout.offsetWidth)
  const offset = includePlotLeft ? u.bbox.left / dpr : 0
  const left = offset + Math.min(Math.max(0, u.cursor.left ?? 0), maxLeft)
  readout.textContent = text
  readout.hidden = false
  readout.style.transform = `translateX(${Math.round(left)}px)`
}

export function mountResponsiveUPlot(
  host: HTMLDivElement,
  readout: HTMLSpanElement | null,
  opts: uPlot.Options,
  data: uPlot.AlignedData,
  height: number
): { plot: uPlot; dispose: () => void } {
  const plot = new uPlot(opts, data, host)
  const ro = new ResizeObserver(() => {
    const w = Math.floor(host.clientWidth)
    if (w > 0 && w !== plot.width) plot.setSize({ width: w, height })
  })
  ro.observe(host)
  return {
    plot,
    dispose() {
      ro.disconnect()
      plot.destroy()
      if (readout) readout.hidden = true
    },
  }
}
