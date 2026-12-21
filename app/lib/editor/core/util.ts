// Pure runtime-agnostic helpers shared across editor core, export, agent, and UI.
// Zero DOM, React, or Node imports.

export const clamp = (v: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, v));
export const clamp01 = (v: number) => (v <= 0 ? 0 : v >= 1 ? 1 : v);
export const escapeRegex = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
export const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

/** Whole seconds → "M:SS". */
export const formatClock = (seconds: number) => {
  const s = Math.max(0, Math.floor(seconds));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
};

export function base64ToBytes(encoded: string): Uint8Array<ArrayBuffer> {
  const binary = atob(encoded);
  const bytes = new Uint8Array(new ArrayBuffer(binary.length));
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

/** Chunked to avoid exceeding the argument stack on full-resolution frame buffers. */
export function bytesToBase64(bytes: Uint8Array): string {
  const chunks: Array<string> = [];
  for (let at = 0; at < bytes.length; at += 32768) {
    chunks.push(String.fromCharCode(...bytes.subarray(at, at + 32768)));
  }
  return btoa(chunks.join(""));
}
