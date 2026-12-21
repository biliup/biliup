// Adapted from Uncut, MIT; see licenses/uncut/LICENSE.
// Built-in editing recipes and checklist parsing shared by the editor and assistant.

/** Built-in editing skills, addressed by the same names in the panel and chat. */
export const BUILTIN_IDS = {
  launch: "launch-promo",
  demo: "product-demo",
  talking: "talking-head",
  social: "social-cutdown",
  explainer: "explainer",
  titles: "title-sequence",
  motion: "motion-craft",
  sound: "sound-design",
  brand: "brand-application",
  /** D232: the skill "Make from reference" in the Brand tab calls. */
  brandKit: "make-brand-kit",
  /** D292: a one-take, never-cut motion film on the beat (render(t) graphics, biliup:lib/motion.js). */
  film: "motion-film",
} as const;


/** A checklist's heading: "Review checklist", "Checklist", "Check before handing it over". */
const CHECK_HEAD = /^\s*(review checklist|checklist|check before handing it over|before handing it over)\b/i;
const BULLET = /^\s*[-–]\s+(.*\S)\s*$/;

/** The "Review checklist" lines of a skill's body (the critic checks them), at most 12. */
export function skillChecklist(body: string): Array<string> {
  const lines = body.split(/\r?\n/);
  const at = lines.findIndex((l) => CHECK_HEAD.test(l));
  if (at < 0) return [];
  const out: Array<string> = [];
  for (const l of lines.slice(at + 1)) {
    const m = BULLET.exec(l);
    if (m) out.push(m[1]!.slice(0, 240));
    else if (l.trim() && out.length) break;
  }
  return out.slice(0, 12);
}

/** English/Chinese time units, compound durations and clocks; a range uses its longer end. */
export function durationSeconds(d: string | undefined): number | undefined {
  if (!d || /^\s*[-−]/.test(d)) return undefined;
  const parse = (text: string): number | undefined => {
    if (/^\s*[-−]/.test(text)) return undefined;
    const clock = /(?:^|[^\d:])(\d+):(\d{2})(?::(\d{2}))?(\.\d+)?(?![\d:])/.exec(text);
    if (clock) {
      const middle = Number(clock[2]), last = clock[3] === undefined ? undefined : Number(clock[3]);
      if (middle >= 60 || (last !== undefined && last >= 60)) return undefined;
      return (last === undefined ? Number(clock[1]) * 60 + middle : Number(clock[1]) * 3600 + middle * 60 + last) + Number(clock[4] ?? 0);
    }
    const units = [...text.matchAll(/(\d+(?:\.\d+)?)\s*(毫秒|milliseconds?|ms|小时|hours?|hrs?|h|分钟|分|minutes?|mins?|m|秒钟|秒|seconds?|secs?|s)(?![a-z])/gi)];
    if (units.length) return units.reduce((sum, match) => {
      const unit = match[2]!.toLowerCase();
      const scale = /^(?:毫秒|milliseconds?|ms)$/.test(unit) ? 0.001 : /^(?:小时|hours?|hrs?|h)$/.test(unit) ? 3600 : /^(?:分钟|分|minutes?|mins?|m)$/.test(unit) ? 60 : 1;
      return sum + Number(match[1]) * scale;
    }, 0);
    return /^\s*\d+(?:\.\d+)?\s*$/.test(text) ? Number(text) : undefined;
  };
  const parts = d.trim().replace(/(\d)\s*-\s*(?=[a-z]|小时|分钟|分|秒|毫秒)/gi, '$1 ').split(/\s*(?:[-–—~～]|到|至|\bto\b)\s*/i);
  const values = parts.map(parse).filter((value): value is number => value !== undefined && Number.isFinite(value) && value > 0);
  return values.length ? Math.max(...values) : undefined;
}

export { findingKind, guessVideoType, skillIdsOf, intendedOf, isIntended, isVideoType, OPTIONAL_BAR, REQUIRED_BAR, reviewRubric, RUBRIC_CATEGORIES, rubricBar, scoredCategories, soundProfileFor, VIDEO_TYPE_NAMES, VIDEO_TYPES, DEFECT_KINDS } from "@/app/lib/editor/core/skills/rubric";
export type { FindingRef, IntendedRef, Rubric, RubricBrief, RubricCategory, RubricLevel, VideoType } from "@/app/lib/editor/core/skills/rubric";
