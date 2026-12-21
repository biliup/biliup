// Adapted from Uncut, MIT; see licenses/uncut/LICENSE.
// Names instead of ids for people (D142, AG5) and the agent's <context> block for what the user
// pointed at in the composer (D140, D141). Ids ("m-dji-0005", "title-1") stay in the protocol and
// the agent's prompt; what the user reads says "DJI_0005" and "Kraków from above".
import { componentInfo } from "@/app/lib/editor/core/visual/components";
import { effectInfo } from "@/app/lib/editor/core/visual/fx/defs";
import { transitionName } from "@/app/lib/editor/core/visual/transitions";
import { layout, visualsAt } from "@/app/lib/editor/core/timeline/timeline";
import type { Item, Project } from "@/app/lib/editor/core/timeline/types";
import { escapeRegex } from "@/app/lib/editor/core/util";

export type MentionKind = "media" | "item" | "track" | "marker" | "moment" | "range" | "effect" | "transition" | "region";
export interface Mention {
  readonly kind: MentionKind;
  readonly id: string;
  readonly label: string;
  readonly range?: { readonly start: number; readonly end: number } | undefined;
  readonly frame?: number | undefined;
  /** Issue #118: a region's rectangle on the canvas, in canvas pixels. */
  readonly area?: { readonly x: number; readonly y: number; readonly w: number; readonly h: number } | undefined;
}

const oneLine = (s: string) => s.replace(/\[\[|\]\]|\*\*|`/g, "").replace(/\s+/g, " ").trim();
const cut = (s: string, n = 40) => (s.length > n ? `${s.slice(0, n - 1).trimEnd()}…` : s);

/** An item in words, without its id: its name, its text, its media's name, or what it is. */
export function itemName(project: Project, item: Item): string {
  if (item.name) return item.name;
  if (typeof item.text === "string" && item.text.trim()) return cut(oneLine(item.text));
  if (item.type === "captions") {
    const source = project.media.find((m) => m.id === item.source);
    return source ? `Captions of ${source.name}` : "Captions";
  }
  const media = item.media ? project.media.find((m) => m.id === item.media) : undefined;
  if (media) return media.name;
  if (item.type === "component") {
    if (item.component === "component.solid") return "Background";
    const info = componentInfo(item.component);
    const p = (item.props ?? {}) as Record<string, unknown>;
    const words = [p.title, p.code].find((v): v is string => typeof v === "string" && v.trim() !== "");
    if (info) return words ? `${info.name}: ${cut(words, 30)}` : info.name;
  }
  if (item.type === "graphic" && item.src) return `Graphic ${item.src.replace(/^graphics\//, "")}`;
  return item.type === "text" ? "Text" : item.type === "audio" ? "Sound" : item.type === "clip" ? "Clip" : "Item";
}

/** id → name for the project's media, items and tracks. */
export function namesOf(project: Project): Map<string, string> {
  const names = new Map<string, string>();
  for (const t of project.tracks) {
    names.set(t.id, t.name ?? t.id);
    for (const i of t.items) names.set(i.id, itemName(project, i));
  }
  for (const m of project.media) names.set(m.id, m.name);
  return names;
}

const MEDIA_ID = /(?<![\w-])m-[a-z0-9][a-z0-9-]*(?![\w-])/g;

/**
 * Text for people (AG5): " (id)" after a name goes, media ids become their names (an id no longer
 * in the project loses its "m-"), and item ids that read as ids (with a digit or a hyphen) become
 * the item's name. Track ids alone ("text", "main") are left: they read as words.
 */
export function friendlyText(project: Project | undefined, text: string): string {
  if (!text) return text;
  const names = project ? namesOf(project) : new Map<string, string>();
  let out = text.replace(/ \(([A-Za-z0-9_.:-]+)\)/g, (whole, id: string) => (names.has(id) || /^m-/.test(id) ? "" : whole));
  out = out.replace(MEDIA_ID, (id) => names.get(id) ?? id.slice(2));
  if (project) {
    const items = project.tracks.flatMap((t) => t.items.map((i) => i.id)).filter((id) => /[-\d]/.test(id) && !id.startsWith("m-"));
    if (items.length) {
      const re = new RegExp(`(?<![\\w-])(${items.sort((a, b) => b.length - a.length).map(escapeRegex).join("|")})(?![\\w-])`, "g");
      out = out.replace(re, (id) => names.get(id) ?? id);
    }
  }
  return out;
}

const secs = (frame: number, fps: number) => `${(frame / fps).toFixed(2)} s`;

// D264 (#77): an effect's mention id is "<item id>/<module>" (an item has each effect once); a
// transition's is the id of the item it leads into (an item has one transitionIn).
/** The mention id of an item's effect. */
export const effectMentionId = (itemId: string, module: string) => `${itemId}/${module}`;

const pct = (n: number, of: number) => Math.round((n / of) * 100);

/**
 * Issue #118: a region's <context> line: the rectangle the user dragged over the picture (canvas
 * pixels and fractions of the frame), at a frame or over a stretch, and what's drawn in it then:
 * each visible item whose box overlaps it (texts and graphics, which have no box, are listed as on
 * screen), at the stretch's first, middle and last frames.
 */
export function regionLine(project: Project, m: Pick<Mention, "area" | "frame" | "range">): string {
  const { width, height, fps } = project.canvas;
  const a = m.area ?? { x: 0, y: 0, w: width, h: height };
  const x0 = Math.max(0, Math.round(a.x));
  const y0 = Math.max(0, Math.round(a.y));
  const x1 = Math.min(width, Math.round(a.x + a.w));
  const y1 = Math.min(height, Math.round(a.y + a.h));
  const where = `x ${x0}–${x1}, y ${y0}–${y1} of the ${width}x${height} canvas (${pct(x0, width)}–${pct(x1, width)}% across, ${pct(y0, height)}–${pct(y1, height)}% down)`;
  const from = m.range ? m.range.start : (m.frame ?? 0);
  const to = m.range ? Math.max(m.range.start + 1, m.range.end) : from + 1;
  const when = m.range ? `over frames ${from}–${to} (${secs(from, fps)}–${secs(to, fps)}, end not included)` : `at frame ${from} (${secs(from, fps)})`;
  const { starts } = layout(project);
  const inside: Array<string> = [];
  const shown: Array<string> = [];
  for (const f of [...new Set([from, Math.floor((from + to - 1) / 2), to - 1])]) {
    for (const v of visualsAt(project, starts, f)) {
      if (v.opacity <= 0 || v.item.id.startsWith("dip:")) continue;
      const name = itemName(project, v.item);
      const words = `${v.item.id} (${v.item.type}${name === v.item.id ? "" : ` "${cut(name, 40)}"`}, track ${v.track.id})`;
      if (!v.box) {
        if (!shown.includes(words) && !inside.includes(words)) shown.push(words);
        continue;
      }
      const b = v.box;
      if (b.x < x1 && b.x + b.w > x0 && b.y < y1 && b.y + b.h > y0 && !inside.includes(words)) inside.push(words);
    }
  }
  const what = [inside.length ? `drawn in it: ${inside.slice(0, 8).join("; ")}` : "no clip's box is in it", shown.length ? `also on screen (texts and graphics, place not measured): ${shown.slice(0, 6).join("; ")}` : ""].filter(Boolean).join("; ");
  return `an area of the picture the user marked: ${where}, ${when}; ${what}. render_frames there shows it; change what's in that area (and only for that time) unless they say otherwise`;
}

/** A moment's label (D183): m:ss, with tenths when it isn't on a whole second ("0:12", "1:02.5"). */
export function momentLabel(frame: number, fps: number): string {
  const tenths = Math.round((frame / fps) * 10);
  const m = Math.floor(tenths / 600);
  const rest = tenths - m * 600;
  const s = Math.floor(rest / 10);
  const t = rest % 10;
  return `${m}:${String(s).padStart(2, "0")}${t ? `.${t}` : ""}`;
}

/** A typed moment (D183): "0:12", "1:02.5", "12s", "12.5s" → the frame at fps, or undefined. */
export function parseMoment(text: string, fps: number): number | undefined {
  const clock = /^(\d{1,3}):([0-5]\d)(?:\.(\d{1,2}))?$/.exec(text);
  const plain = /^(\d{1,5})(?:\.(\d{1,2}))?s$/.exec(text);
  let seconds: number;
  if (clock) seconds = Number(clock[1]) * 60 + Number(clock[2]) + (clock[3] ? Number(`0.${clock[3]}`) : 0);
  else if (plain) seconds = Number(plain[1]) + (plain[2] ? Number(`0.${plain[2]}`) : 0);
  else return undefined;
  return Math.round(seconds * fps);
}

/** An effect's chip: "Blur on DJI 0042". */
export const effectLabel = (project: Project, item: Item, name: string) => `${name} on ${itemName(project, item)}`;
/** A transition's chip: "Crossfade into Harbour". */
export const transitionLabel = (project: Project, item: Item) => `${item.transitionIn ? transitionName(item.transitionIn.module) : "Cut"} into ${itemName(project, item)}`;

/** What @ offers in the composer: media, tracks, timeline items and markers, by name. */
export function mentionCandidates(project: Project): Array<Mention & { readonly detail: string }> {
  const fps = project.canvas.fps;
  const out: Array<Mention & { detail: string }> = [];
  for (const m of project.media) out.push({ kind: "media", id: m.id, label: m.name, detail: m.kind === "video" ? "Video" : m.kind === "audio" ? "Sound" : "Image" });
  for (const t of project.tracks) {
    for (const i of t.items) out.push({ kind: "item", id: i.id, label: itemName(project, i), detail: `${t.name ?? t.id}${i.start !== undefined ? `, ${secs(i.start, fps)}` : ""}` });
  }
  for (const t of project.tracks) out.push({ kind: "track", id: t.id, label: t.name ?? t.id, detail: "Track" });
  // D264 (#77): effects and transitions, as the Inspector's Add to chat names them.
  for (const t of project.tracks) {
    for (const i of t.items) {
      for (const e of i.effects ?? []) {
        const info = effectInfo(e.module);
        if (info) out.push({ kind: "effect", id: effectMentionId(i.id, e.module), label: effectLabel(project, i, info.name), detail: "Effect" });
      }
      if (i.transitionIn) out.push({ kind: "transition", id: i.id, label: transitionLabel(project, i), detail: "Transition" });
    }
  }
  for (const mk of project.markers ?? []) out.push({ kind: "marker", id: `frame:${mk.frame}`, label: mk.label ?? `Marker ${secs(mk.frame, fps)}`, frame: mk.frame, detail: "Marker" });
  return out;
}
