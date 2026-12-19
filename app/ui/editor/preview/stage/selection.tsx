// Adapted from Uncut, MIT; see licenses/uncut/LICENSE.
import { isDrawnComponent } from "@/app/lib/editor/core/visual/components";
import { captionCardAt } from "@/app/lib/editor/core/text/captions";
import React, { useLayoutEffect, useMemo, useRef, useState } from "react";
import { findItem, lockOf } from "@/app/ui/editor/timeline/edit";
import { usePlayback, type PlaybackState } from "@/app/ui/editor/preview/playback";
import {useApp} from '@/app/lib/editor/state/store';
import {RECORDING_MASK,type EditorMaskRegion} from '@/app/lib/editor/recording-effects';
import type { ProjectModel } from "@/app/lib/editor/state/project";
import { clipState, keyFrames, type Corner } from "@/app/ui/editor/timeline/clip";

const DYNAMIC_TEXT_MOVES = new Set(["move.word-by-word", "move.typewriter"]);

export function selectClipSelectionFrame(
  s: PlaybackState,
  placed: ReturnType<typeof findItem>,
  eligible: boolean,
  keyed: boolean,
): number {
  if (!eligible || !placed) return -2;
  const f = Math.round(s.frame);
  const local = f - placed.start;
  if (local < 0 || local >= placed.item.duration) return -1;
  return keyed ? f : placed.start;
}

export function selectTextSelectionKey(
  s: PlaybackState,
  shown: ProjectModel,
  placed: ReturnType<typeof findItem>,
  eligible: boolean,
): string {
  if (!eligible || !placed) return "off";
  if (s.hoverMedia) return "skim";
  const raw = !s.playing && s.hover !== undefined ? s.hover : s.frame;
  if (placed.item.type === "captions") {
    const hit = captionCardAt(shown, placed.item, raw);
    return hit ? `c:${hit.card.from}:${hit.card.to}:${hit.n}` : "out";
  }
  const local = raw - placed.start;
  if (local < 0 || local >= placed.item.duration) return "out";
  const inMove = placed.item.animation?.in;
  const outMove = placed.item.animation?.out;
  const f = Math.floor(local);
  const inDynamic = !!inMove && DYNAMIC_TEXT_MOVES.has(inMove.module) && f < inMove.duration;
  const outDynamic = !!outMove && DYNAMIC_TEXT_MOVES.has(outMove.module) && f >= placed.item.duration - outMove.duration;
  return inDynamic || outDynamic ? `t:${f}` : "in";
}

/**
 * The selected clip's box on the canvas (D75): an outline and four corner handles (drag one to
 * resize; the clip itself drags to move). Follows the playhead (keyed x / y) and drafts.
 */
export function ClipSelection({ project }: { project: ProjectModel }) {
  const {maskEditing,connection,biliupCanEdit}=useApp();
  const selected = usePlayback((s) => s.selected);
  const draft = usePlayback((s) => s.draft);
  const shown = draft && draft.base === project ? draft.project : project;
  const placed = findItem(shown, selected);
  const mask = placed?.item.effects?.find((effect) => effect.module === RECORDING_MASK && !effect.bypass);
  const maskHides = !!(
    placed &&
    mask &&
    maskEditing?.itemId === placed.item.id &&
    (maskEditing.drawing || ((mask.params?.regions ?? []) as EditorMaskRegion[]).some((region) => region.id === maskEditing.regionId))
  );
  const eligible = !!placed && (placed.item.type === "clip" || isDrawnComponent(placed.item)) && !lockOf(placed) && !maskHides;
  const keyed = useMemo(() => (eligible && placed ? keyFrames(placed.item).length > 0 : false), [eligible, placed]);
  const frameKey = usePlayback((s) => selectClipSelectionFrame(s, placed, eligible, keyed));
  if (!eligible || !placed || frameKey < 0) return null;
  const state = clipState(shown, placed.item.id, frameKey);
  if (!state?.inside) return null;
  const { x, y, w, h } = state.box;
  const corners: ReadonlyArray<readonly [Corner, number, number]> = [
    ["nw", x, y],
    ["ne", x + w, y],
    ["sw", x, y + h],
    ["se", x + w, y + h],
  ];
  return (
    <>
      <div className="pv-clip-sel" data-testid="clip-selection" data-item={placed.item.id} style={{ left: x, top: y, width: w, height: h }} />
      {connection==='connected'&&biliupCanEdit&&corners.map(([c, cx, cy]) => (
        <div key={c} className="pv-handle" data-testid="clip-handle" data-handle={c} style={{ left: cx, top: cy }} />
      ))}
    </>
  );
}

/**
 * The selected text's handles on the canvas (F20, D158): four corner marks around the drawn text
 * (measured from the text layer, which lays out at canvas size), so a text just added from the Text
 * tab shows as selected. The text itself drags, and a double click edits it; a corner resizes a text
 * item (issue #72, D242: its font size, the opposite corner staying). Captions only show them.
 */
export function TextSelection({ layer, project }: { layer: React.RefObject<HTMLDivElement | null>; project: ProjectModel }) {
  const {connection,biliupCanEdit}=useApp();
  const selected = usePlayback((s) => s.selected);
  const draft = usePlayback((s) => s.draft);
  const shown = draft && draft.base === project ? draft.project : project;
  const placed = findItem(shown, selected);
  const eligible = !!placed && !placed.track.hidden && (placed.item.type === "text" || placed.item.type === "captions");
  const frameKey = usePlayback((s) => selectTextSelectionKey(s, shown, placed, eligible));
  const layoutKey = useMemo(
    () =>
      eligible && placed
        ? JSON.stringify([
            placed.item.id,
            placed.item.type,
            placed.item.text,
            placed.item.anchor,
            placed.item.style,
            placed.item.transform?.x,
            placed.item.transform?.y,
            placed.item.transform?.w,
            shown.canvas.width,
            shown.canvas.height,
            shown.theme,
            frameKey,
          ])
        : "",
    [eligible, placed, shown.canvas.width, shown.canvas.height, shown.theme, frameKey],
  );
  const [box, setBox] = useState<{ x: number; y: number; w: number; h: number } | undefined>();
  const measuredRef = useRef<{
    el: HTMLElement | null;
    key: string;
    text: string;
    box: { x: number; y: number; w: number; h: number } | undefined;
  }>({ el: null, key: "", text: "", box: undefined });
  useLayoutEffect(() => {
    if (!eligible || selected === undefined || frameKey === "off" || frameKey === "out" || frameKey === "skim") {
      measuredRef.current = { el: null, key: "", text: "", box: undefined };
      return;
    }
    let raf = 0;
    const measure = () => {
      const el = layer.current?.querySelector<HTMLElement>(`.pv-text.sel-box[data-item="${CSS.escape(selected)}"]`) ?? null;
      if (!el) {
        measuredRef.current = { el: null, key: "", text: "", box: undefined };
        setBox((prev) => (prev ? undefined : prev));
        return;
      }
      const text = el.textContent ?? "";
      const cached = measuredRef.current;
      if (cached.el === el && cached.key === layoutKey && cached.text === text && cached.box) {
        const next = cached.box;
        setBox((prev) => (prev && prev.x === next.x && prev.y === next.y && prev.w === next.w && prev.h === next.h ? prev : next));
        return;
      }
      const w = el.offsetWidth;
      const next = w > 0 ? { x: el.offsetLeft, y: el.offsetTop, w, h: el.offsetHeight } : undefined;
      measuredRef.current = next ? { el, key: layoutKey, text, box: next } : { el: null, key: "", text: "", box: undefined };
      setBox((prev) => (prev && next && prev.x === next.x && prev.y === next.y && prev.w === next.w && prev.h === next.h) || (!prev && !next) ? prev : next);
    };
    measure();
    // The text layer is redrawn after this render: measure again once it has been.
    if (typeof globalThis.requestAnimationFrame === "function") {
      raf = globalThis.requestAnimationFrame(measure);
    }
    return () => {
      if (raf && typeof globalThis.cancelAnimationFrame === "function") {
        globalThis.cancelAnimationFrame(raf);
      }
    };
  }, [eligible, selected, frameKey, layoutKey, layer]);
  const shownBox = eligible && selected !== undefined && frameKey !== "off" && frameKey !== "out" && frameKey !== "skim" ? box : undefined;
  const resizable = connection==='connected'&&biliupCanEdit&&placed?.item.type === "text" && placed.item.anchor !== "bottom" && !lockOf(placed);
  if (!shownBox) return null;
  const corners = [
    ["nw", shownBox.x, shownBox.y],
    ["ne", shownBox.x + shownBox.w, shownBox.y],
    ["sw", shownBox.x, shownBox.y + shownBox.h],
    ["se", shownBox.x + shownBox.w, shownBox.y + shownBox.h],
  ] as const;
  return (
    <>
      {corners.map(([c, cx, cy]) => (
        <div key={c} className="pv-handle text" data-testid="text-handle" data-item={selected} data-corner={c} data-text-handle={resizable ? c : undefined} style={{ left: cx, top: cy }} />
      ))}
    </>
  );
}
