import type {Item,ModuleUse} from './types'
import type {MaskRegion} from '../../../renders'

export const RECORDING_MASK='effect.biliup-mask'
/** Coordinates use the source picture; intervals use milliseconds from the clip's start. */
export type EditorMaskRegion=Omit<MaskRegion,'asset_id'>&{image?:{media:string}}
export type MaskInterval=EditorMaskRegion['intervals'][number]

export function maskRegions(item:Item):EditorMaskRegion[]{
 return (item.effects?.find(effect=>effect.module===RECORDING_MASK&&!effect.bypass)?.params?.regions??[]) as EditorMaskRegion[]
}

export function mergeMaskRanges(intervals:ReadonlyArray<MaskInterval>):MaskInterval[]{
 const sorted=intervals.filter(span=>span.to_ms>span.from_ms).slice().sort((a,b)=>a.from_ms-b.from_ms)
 const merged:MaskInterval[]=[]
 for(const span of sorted){const previous=merged.at(-1);if(previous&&span.from_ms<=previous.to_ms)previous.to_ms=Math.max(previous.to_ms,span.to_ms);else merged.push({...span})}
 return merged
}

/** Inclusive clip-local integer frame span `[first, last]` where `from_ms <= frame * 1000 / fps < to_ms`. */
export function maskFrameSpan(span:MaskInterval,fps:number):[number,number]|undefined{
 if(!(fps>0)||!Number.isFinite(fps)||!(span.to_ms>span.from_ms)||span.to_ms<=0)return undefined
 const fromMs=Math.max(0,span.from_ms),toMs=span.to_ms
 const fpsMilli=Math.round(fps*1000)
 if(Number.isSafeInteger(fromMs)&&Number.isSafeInteger(toMs)&&fpsMilli>0&&Math.abs(fps*1000-fpsMilli)<1e-6){
  const scale=1_000_000n,rate=BigInt(fpsMilli)
  const first=Number((BigInt(fromMs)*rate+scale-1n)/scale)
  const last=Number((BigInt(toMs)*rate-1n)/scale)
  return first<=last?[first,last]:undefined
 }
 let first=Math.max(0,Math.floor((fromMs*fps)/1000))
 while((first*1000)/fps<fromMs)first++
 while(first>0&&((first-1)*1000)/fps>=fromMs)first--
 let last=Math.floor((toMs*fps)/1000)
 while(last>=0&&(last*1000)/fps>=toMs)last--
 while(((last+1)*1000)/fps<toMs)last++
 return last>=0&&first<=last?[first,last]:undefined
}

export function maskFrameRanges(intervals:ReadonlyArray<MaskInterval>,fps:number):Array<[number,number]>{
 const spans=intervals
  .flatMap(span=>{
   const range=maskFrameSpan(span,fps)
   return range?[range]:[]
  })
  .sort((a,b)=>a[0]-b[0]||a[1]-b[1])
 const merged:Array<[number,number]>=[]
 for(const [first,last] of spans){
  const previous=merged.at(-1)
  if(previous&&first<=previous[1]+1)previous[1]=Math.max(previous[1],last)
  else merged.push([first,last])
 }
 return merged
}

export function isMaskActiveAt(intervals:ReadonlyArray<MaskInterval>,localSeconds:number,fps:number):boolean{
 if(!intervals.length)return true
 if(!Number.isFinite(localSeconds)||!(fps>0)||!Number.isFinite(fps))return false
 const frame=Math.floor(localSeconds*fps+1e-7)
 if(frame<0)return false
 return maskFrameRanges(intervals,fps).some(([first,last])=>frame>=first&&frame<=last)
}

/** Crop and retime along with the picture, including a negative start when extending a clip. */
export function sliceMaskEffects(item:Item,from:number,to:number,duration:number,fps:number):Item['effects']{
 if(!item.effects)return undefined
 const first=from*1000/fps,last=to*1000/fps,ratio=duration/(to-from),end=Math.max(1,Math.round(duration*1000/fps))
 const effects:ModuleUse[]=item.effects.flatMap(effect=>{
  if(effect.module!==RECORDING_MASK)return [effect]
  const original=(effect.params?.regions??[]) as EditorMaskRegion[]
  const regions=original.flatMap(region=>{
   if(!region.intervals.length)return [region]
   const intervals=mergeMaskRanges(region.intervals.flatMap(span=>{
    const a=Math.max(first,span.from_ms),b=Math.min(last,span.to_ms)
    if(b<=a)return []
    const from_ms=Math.max(0,Math.min(end-1,Math.round((a-first)*ratio)))
    const to_ms=Math.max(from_ms+1,Math.min(end,Math.round((b-first)*ratio)))
    return [{from_ms,to_ms}]
   }))
   // An empty interval list means the whole clip. A discarded timed region must disappear.
   return intervals.length?[{...region,intervals}]:[]
  })
  return original.length&&!regions.length?[]:[{...effect,params:{...effect.params,regions}}]
 })
 return effects.length?effects:undefined
}
