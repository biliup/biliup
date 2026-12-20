#!/usr/bin/env node
/**
 * Idempotently merges biliup iOS Info.plist overlay keys into the generated
 * Tauri iOS project (`gen/apple/.../Info.plist`) after `tauri ios init`.
 *
 * Usage:
 *   node tauri-app/src-tauri/mobile/ios/apply-ios-overlays.mjs
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcTauriDir = path.resolve(__dirname, "..", "..");

const OVERLAY_ENTRIES = [
  {
    key: "NSAppTransportSecurity",
    block: [
      "\t<key>NSAppTransportSecurity</key>",
      "\t<dict>",
      "\t\t<key>NSAllowsLocalNetworking</key>",
      "\t\t<true/>",
      "\t</dict>",
    ].join("\n"),
  },
  {
    key: "UIFileSharingEnabled",
    block: "\t<key>UIFileSharingEnabled</key>\n\t<true/>",
  },
  {
    key: "LSSupportsOpeningDocumentsInPlace",
    block: "\t<key>LSSupportsOpeningDocumentsInPlace</key>\n\t<true/>",
  },
  {
    key: "UIBackgroundModes",
    block: [
      "\t<key>UIBackgroundModes</key>",
      "\t<array>",
      "\t\t<string>fetch</string>",
      "\t\t<string>processing</string>",
      "\t</array>",
    ].join("\n"),
  },
  {
    key: "UIRequiresFullScreen",
    block: "\t<key>UIRequiresFullScreen</key>\n\t<false/>",
  },
];

function findInfoPlists(root) {
  const results = [];
  if (!fs.existsSync(root)) return results;
  const stack = [root];
  while (stack.length > 0) {
    const current = stack.pop();
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const fullPath = path.join(current, entry.name);
      if (entry.isDirectory()) {
        if (entry.name === "Pods" || entry.name === "DerivedData" || entry.name.endsWith(".xcodeproj")) {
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

function escapeRegex(value) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function upsertPlistEntry(plist, key, block) {
  const keyTag = `<key>${escapeRegex(key)}</key>`;
  const pattern = new RegExp(
    `[ \\t]*${keyTag}\\s*(?:<true/>|<false/>|<string>[^<]*</string>|<integer>[^<]*</integer>|<array>[\\s\\S]*?</array>|<dict>[\\s\\S]*?</dict>)`,
    "m",
  );
  if (pattern.test(plist)) {
    return plist.replace(pattern, block);
  }
  const closeDictIdx = plist.lastIndexOf("</dict>");
  if (closeDictIdx === -1) {
    throw new Error("Invalid Info.plist: missing closing </dict>");
  }
  return `${plist.slice(0, closeDictIdx)}${block}\n${plist.slice(closeDictIdx)}`;
}

function main() {
  const overlayFile = path.join(__dirname, "Info.plist.overlay.xml");
  if (!fs.existsSync(overlayFile)) {
    console.error(`[apply-ios-overlays] Missing overlay template: ${overlayFile}`);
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
    for (const entry of OVERLAY_ENTRIES) {
      updated = upsertPlistEntry(updated, entry.key, entry.block);
    }
    if (updated !== original) {
      fs.writeFileSync(plistPath, updated, "utf8");
      console.log(`[apply-ios-overlays] Updated ${plistPath}`);
    } else {
      console.log(`[apply-ios-overlays] Already up to date: ${plistPath}`);
    }
  }
}

main();
