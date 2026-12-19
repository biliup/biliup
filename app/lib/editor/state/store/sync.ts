// Adapted from Uncut, MIT; see licenses/uncut/LICENSE.
import type { ProjectSnapshot, ImportJob, AnalysisJob } from "@/app/lib/editor/contracts";
import { playback } from "@/app/ui/editor/preview/playback";
import { layoutOf } from "@/app/lib/editor/state/project";
import { state, set, projectOf, currentEditorStore } from "@/app/lib/editor/state/store/core";
import { actions } from "@/app/lib/editor/state/store/actions";
import { retryActivePreviews } from '@/app/ui/editor/preview/resources';
import type { EditorStore } from "@/app/lib/editor/project-store";
import type { AppStateShape } from "@/app/lib/editor/state/store/types";

type RevisionWatermarks = {
  readonly server: Map<string, number>;
  readonly dirty: Map<string, number>;
};

// Per-store watermarks prevent cross-session leakage and separate authoritative server revisions
// from unsaved local conflict drafts (whose temporary revisions can exceed the next saved revision).
const storeWatermarks = new WeakMap<EditorStore, RevisionWatermarks>();
const fallbackWatermarks: RevisionWatermarks = { server: new Map(), dirty: new Map() };

function watermarksFor(store: EditorStore | undefined = currentEditorStore()): RevisionWatermarks {
  if (!store) return fallbackWatermarks;
  let marks = storeWatermarks.get(store);
  if (!marks) {
    marks = { server: new Map(), dirty: new Map() };
    storeWatermarks.set(store, marks);
  }
  return marks;
}

/** Re-anchor or clear synced revision watermarks when opening, reloading, or resolving save conflicts. */
export function resetSyncedRevision(dir?: string, revision?: number, store: EditorStore | undefined = currentEditorStore()) {
  const marks = watermarksFor(store);
  if (dir === undefined) {
    marks.server.clear();
    marks.dirty.clear();
    return;
  }
  marks.dirty.delete(dir);
  if (revision === undefined) marks.server.delete(dir);
  else marks.server.set(dir, revision);
}

/** Synchronize the playback transport bounds with a snapshot's timeline layout. */
export function syncProjectPlayback(snapshot: ProjectSnapshot) {
  const { frames, end } = layoutOf(projectOf(snapshot));
  playback.setProject(frames, projectOf(snapshot).canvas.fps, end);
}

/** From the subscription or an authoritative session transition: always applied. */
export function applyFromServer(snapshot: ProjectSnapshot | null, options?: { readonly resetRevision?: boolean; readonly dirty?: boolean }) {
  const marks = watermarksFor();
  const previousDir = state.snapshot?.dir;
  const switched = snapshot?.dir !== previousDir;
  if (switched && previousDir) marks.dirty.delete(previousDir);
  if (snapshot) {
    const isDirty = options?.dirty ?? Boolean(state.biliupDirty);
    if (isDirty && !options?.resetRevision) {
      marks.dirty.set(snapshot.dir, Math.max(marks.dirty.get(snapshot.dir) ?? -1, snapshot.revision));
    } else {
      marks.dirty.delete(snapshot.dir);
      const previous = options?.resetRevision || switched ? -1 : (marks.server.get(snapshot.dir) ?? -1);
      marks.server.set(snapshot.dir, Math.max(previous, snapshot.revision));
    }
  } else if (previousDir) {
    marks.server.delete(previousDir);
    marks.dirty.delete(previousDir);
  }
  set({
    snapshot,
    ...(switched ? { notice: undefined, importReport: undefined, exportOpen: false, panelRequest: undefined, agentChange: undefined, agentDraft: "", agentMentions: [], agentImages: [], agentQueued: undefined } : {}),
  });
  // Then the playhead follows the project: back to the start for another project, clamped when it
  // got shorter. After the snapshot, so nothing draws the old project at the reset playhead (the
  // preview of the old project ignores changes once the open folder isn't its own).
  if (switched) playback.reset();
  // D186: the brand state follows the project (its kits, skills and choice).
  if (switched) void actions.brandGet();
  if (snapshot) syncProjectPlayback(snapshot);
}

/** From a call result: applied only if it is newer than anything shown (or matches the active authoritative snapshot). */
export function applyFromCall(snapshot: ProjectSnapshot, options?: { readonly dirty?: boolean }) {
  const marks = watermarksFor();
  const isDirty = options?.dirty ?? Boolean(state.biliupDirty);
  const watermark = isDirty
    ? Math.max(marks.server.get(snapshot.dir) ?? -1, marks.dirty.get(snapshot.dir) ?? -1)
    : (marks.server.get(snapshot.dir) ?? -1);
  const sameCurrentProject = snapshot.revision === watermark
    && state.snapshot?.dir === snapshot.dir
    && projectOf(snapshot) === projectOf(state.snapshot);
  if (snapshot.revision < watermark || (snapshot.revision === watermark && !sameCurrentProject)) return;
  applyFromServer(snapshot, { dirty: isDirty });
}

// Finished jobs whose result has been shown (or that finished before this window saw them).
const reported = new Set<string>();
let jobsSeen = false;

/** Jobs as the server reports them: progress, finished results and newly made posters. */
export function onJobs(jobs: ReadonlyArray<ImportJob>) {
  const before = new Map(state.jobs.map((j) => [j.id, j]));
  let report = state.importReport;
  let posters = false;
  for (const job of jobs) {
    const prev = before.get(job.id);
    if (prev?.postersDone !== job.postersDone && job.postersDone > 0) posters = true;
    const finished = job.phase === "done" || job.phase === "failed";
    // On (re)connect, jobs that finished earlier are history, not news.
    if (finished && !jobsSeen) reported.add(job.id);
    if (finished && !reported.has(job.id)) {
      reported.add(job.id);
      posters = true;
      // The agent's imports (D65) are reported in its turn, not as the Library's import report.
      if (job.projectDir === state.snapshot?.dir && !job.agent) {
        const failed = job.phase === "failed" ? job.result?.failed ?? [{ path: `${job.total} file${job.total === 1 ? "" : "s"}`, message: job.error ?? "The import stopped." }] : job.result?.failed ?? [];
        const skipped = job.result?.skipped ?? [];
        report = failed.length || skipped.length ? { ...report, failed: [...(report?.failed ?? []), ...failed], skipped: [...(report?.skipped ?? []), ...skipped] } : report;
      }
    }
  }
  jobsSeen = true;
  set({ jobs, importReport: report });
  if (posters) retryActivePreviews();
}

/** The open project's analysis jobs for a media item (also joined ones, same content) that are waiting or running. */
export const activeAnalyses = (s: AppStateShape, mediaId: string) =>
  s.analysisJobs.filter((j) => j.projectDir === s.snapshot?.dir && (j.mediaId === mediaId || j.mediaIds.includes(mediaId)) && j.version === (s.snapshot ? projectOf(s.snapshot).media.find(m => m.id === mediaId)?.path : undefined) && (j.phase === "queued" || j.phase === "running"));

// Analysis jobs this window saw waiting or running: if one of them fails, the Library says why
// (a cancel, by the user or a project closing, says nothing).
const analysesWatched = new Set<string>();
export function onAnalysisJobs(analysisJobs: ReadonlyArray<AnalysisJob>) {
  let analysisError = state.analysisError;
  for (const job of analysisJobs) {
    if (job.phase === "queued" || job.phase === "running") analysesWatched.add(job.id);
    else if (analysesWatched.delete(job.id) && job.phase === "failed" && job.projectDir === state.snapshot?.dir) {
      const name = state.snapshot ? (projectOf(state.snapshot).media.find((m) => m.id === job.mediaId)?.name ?? job.mediaId) : job.mediaId;
      analysisError = `Couldn't analyse ${name}: ${job.error ?? "the analysis stopped."}`;
    }
  }
  set({ analysisJobs, analysisError });
}

/** The open project's import jobs that are still running or waiting. */
export const activeJobs = (s: AppStateShape) => s.jobs.filter((j) => j.projectDir === s.snapshot?.dir && j.phase !== "done" && j.phase !== "failed");
