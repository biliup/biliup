#!/usr/bin/env node
/**
 * Idempotently merges biliup iOS Info.plist overlay keys from
 * `Info.plist.overlay.xml` into the generated Tauri iOS project
 * (`gen/apple/.../Info.plist`) after `tauri ios init`.
 *
 * Uses a balanced XML tag parser so arbitrarily nested `<dict>` and `<array>`
 * values (e.g. `NSAppTransportSecurity` with `NSExceptionDomains`) are updated
 * safely without fragile non-greedy regexes, and validates output with `plutil`
 * on macOS.
 *
 * Usage:
 *   node tauri-app/src-tauri/mobile/ios/apply-ios-overlays.mjs
 *
 * Optional env override for testing:
 *   BILIUP_SRC_TAURI_DIR=/path/to/scratch/src-tauri
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcTauriDir = process.env.BILIUP_SRC_TAURI_DIR
  ? path.resolve(process.env.BILIUP_SRC_TAURI_DIR)
  : path.resolve(__dirname, "..", "..");

function findInfoPlists(root) {
  const results = [];
  if (!fs.existsSync(root)) return results;
  const stack = [root];
  while (stack.length > 0) {
    const current = stack.pop();
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const fullPath = path.join(current, entry.name);
      if (entry.isDirectory()) {
        if (
          entry.name === "Pods" ||
          entry.name === "DerivedData" ||
          entry.name.endsWith(".xcodeproj")
        ) {
          continue;
        }
        stack.push(fullPath);
      } else if (entry.name === "Info.plist") {
        // Prefer iOS app Info.plist targets (skip macOS bundles if both exist).
        if (!fullPath.includes("macOS") && !fullPath.includes("_mac")) {
          results.push(fullPath);
        }
      }
    }
  }
  return results;
}

/**
 * Finds the matching closing tag `</tagName>` starting after the opening tag
 * at `openEndIdx`, tracking arbitrary nesting depth of `<tagName ...>` /
 * `</tagName>` while ignoring XML comments.
 */
function findMatchingCloseTag(xml, tagName, openEndIdx) {
  const tokenRe = new RegExp(
    `<!--([\\s\\S]*?)-->|<(\\/?)${tagName}(?=[\\s/>])([^>]*)>`,
    "g",
  );
  tokenRe.lastIndex = openEndIdx;
  let depth = 1;
  let match;
  while ((match = tokenRe.exec(xml)) !== null) {
    if (match[1] !== undefined) {
      // XML comment
      continue;
    }
    const isClosing = match[2] === "/";
    const attrs = match[3] || "";
    const isSelfClosing = !isClosing && attrs.trimEnd().endsWith("/");
    if (isSelfClosing) {
      continue;
    }
    if (isClosing) {
      depth -= 1;
      if (depth === 0) {
        return {
          closeStart: match.index,
          closeEnd: tokenRe.lastIndex,
        };
      }
    } else {
      depth += 1;
    }
  }
  throw new Error(`Unclosed <${tagName}> element in plist XML`);
}

/**
 * Locates the top-level `<dict>...</dict>` inside `<plist>`.
 */
function findRootDictSpan(xml) {
  const openMatch = /<dict(?:\s[^>]*)?>/.exec(xml);
  if (!openMatch) {
    throw new Error("Invalid Info.plist: missing root <dict>");
  }
  const openStart = openMatch.index;
  const openEnd = openStart + openMatch[0].length;
  const { closeStart, closeEnd } = findMatchingCloseTag(xml, "dict", openEnd);
  return { openStart, openEnd, closeStart, closeEnd };
}

/**
 * Skips whitespace and XML comments starting at `pos` up to `limit`.
 */
function skipWhitespaceAndComments(xml, pos, limit) {
  let idx = pos;
  while (idx < limit) {
    while (idx < limit && /\s/.test(xml[idx])) {
      idx += 1;
    }
    if (xml.startsWith("<!--", idx)) {
      const endComment = xml.indexOf("-->", idx + 4);
      if (endComment === -1 || endComment + 3 > limit) {
        throw new Error("Unterminated XML comment in plist");
      }
      idx = endComment + 3;
      continue;
    }
    break;
  }
  return idx;
}

/**
 * Parses one complete plist XML element starting at `start` (must point at `<`).
 * Returns `{ tagName, start, end }`.
 */
function parsePlistElement(xml, start, limit) {
  const tagMatch = /^<([A-Za-z0-9_:-]+)([^>]*)>/.exec(xml.slice(start, limit));
  if (!tagMatch) {
    throw new Error(`Unexpected plist content near offset ${start}`);
  }
  const tagName = tagMatch[1];
  const attrs = tagMatch[2] || "";
  const openEnd = start + tagMatch[0].length;
  if (attrs.trimEnd().endsWith("/")) {
    return { tagName, start, end: openEnd };
  }
  const { closeEnd } = findMatchingCloseTag(xml, tagName, openEnd);
  return { tagName, start, end: closeEnd };
}

/**
 * Parses all direct `<key>...</key><value>...</value>` entries in the root
 * `<dict>` of a plist XML document.
 */
function parseRootDictEntries(xml) {
  const span = findRootDictSpan(xml);
  const entries = [];
  let cursor = span.openEnd;

  while (cursor < span.closeStart) {
    cursor = skipWhitespaceAndComments(xml, cursor, span.closeStart);
    if (cursor >= span.closeStart) break;

    const keyEl = parsePlistElement(xml, cursor, span.closeStart);
    if (keyEl.tagName !== "key") {
      throw new Error(`Expected <key> inside root <dict>, found <${keyEl.tagName}>`);
    }
    const keyInner = xml
      .slice(keyEl.start + "<key>".length, keyEl.end - "</key>".length)
      .trim();

    const valueStart = skipWhitespaceAndComments(xml, keyEl.end, span.closeStart);
    if (valueStart >= span.closeStart) {
      throw new Error(`Missing value element for plist key "${keyInner}"`);
    }
    const valEl = parsePlistElement(xml, valueStart, span.closeStart);

    // Include leading horizontal indentation on the key's line for clean replacement.
    const lineStart = xml.lastIndexOf("\n", keyEl.start - 1) + 1;
    const leadingSlice = xml.slice(lineStart, keyEl.start);
    const blockStart = /^[ \t]*$/.test(leadingSlice) ? lineStart : keyEl.start;

    entries.push({
      key: keyInner,
      start: blockStart,
      end: valEl.end,
      block: xml.slice(blockStart, valEl.end),
    });
    cursor = valEl.end;
  }

  return { span, entries };
}

function upsertPlistEntry(plist, key, block) {
  const { span, entries } = parseRootDictEntries(plist);
  const existing = entries.find((entry) => entry.key === key);
  if (existing) {
    return `${plist.slice(0, existing.start)}${block}${plist.slice(existing.end)}`;
  }

  const beforeClose = plist.slice(0, span.closeStart);
  const needsLeadingNewline = beforeClose.length > 0 && !beforeClose.endsWith("\n");
  return `${beforeClose}${needsLeadingNewline ? "\n" : ""}${block}\n${plist.slice(span.closeStart)}`;
}

function validatePlistOnMacOS(plistPath) {
  if (process.platform !== "darwin") return;
  execFileSync("plutil", ["-lint", plistPath], { stdio: "inherit" });
}

function main() {
  const overlayFile = path.join(__dirname, "Info.plist.overlay.xml");
  if (!fs.existsSync(overlayFile)) {
    console.error(`[apply-ios-overlays] Missing overlay template: ${overlayFile}`);
    process.exit(1);
  }

  const overlayXml = fs.readFileSync(overlayFile, "utf8");
  const { entries: overlayEntries } = parseRootDictEntries(overlayXml);
  if (overlayEntries.length === 0) {
    console.error(`[apply-ios-overlays] No overlay entries found in ${overlayFile}`);
    process.exit(1);
  }

  const candidates = [
    ...findInfoPlists(path.join(srcTauriDir, "gen", "apple")),
    ...findInfoPlists(path.join(srcTauriDir, "gen", "ios")),
  ];
  const unique = [...new Set(candidates)];
  if (unique.length === 0) {
    console.error(
      "[apply-ios-overlays] No generated iOS Info.plist found under src-tauri/gen/apple or src-tauri/gen/ios. Run `npx tauri ios init` first.",
    );
    process.exit(1);
  }

  for (const plistPath of unique) {
    const original = fs.readFileSync(plistPath, "utf8");
    let updated = original;
    for (const entry of overlayEntries) {
      updated = upsertPlistEntry(updated, entry.key, entry.block);
    }
    if (updated !== original) {
      fs.writeFileSync(plistPath, updated, "utf8");
      validatePlistOnMacOS(plistPath);
      console.log(`[apply-ios-overlays] Updated ${plistPath}`);
    } else {
      validatePlistOnMacOS(plistPath);
      console.log(`[apply-ios-overlays] Already up to date: ${plistPath}`);
    }
  }
}

main();
