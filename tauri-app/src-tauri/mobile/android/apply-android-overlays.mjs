#!/usr/bin/env node
/**
 * Idempotently applies biliup Android native overlays to `gen/android/` after
 * running `tauri android init`.
 *
 * Usage:
 *   node tauri-app/src-tauri/mobile/android/apply-android-overlays.mjs
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcTauriDir = path.resolve(__dirname, "..", "..");
const androidDir = path.join(srcTauriDir, "gen", "android");
const appMainDir = path.join(androidDir, "app", "src", "main");
const manifestPath = path.join(appMainDir, "AndroidManifest.xml");
const xmlDir = path.join(appMainDir, "res", "xml");
const javaRoot = path.join(appMainDir, "java");

const REQUIRED_PERMISSIONS = [
  "android.permission.INTERNET",
  "android.permission.ACCESS_NETWORK_STATE",
  "android.permission.FOREGROUND_SERVICE",
  "android.permission.FOREGROUND_SERVICE_DATA_SYNC",
  "android.permission.WAKE_LOCK",
  "android.permission.POST_NOTIFICATIONS",
];

function findMainActivityDir(root) {
  const stack = [root];
  while (stack.length > 0) {
    const current = stack.pop();
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const fullPath = path.join(current, entry.name);
      if (entry.isDirectory()) {
        stack.push(fullPath);
      } else if (entry.name === "MainActivity.kt" || entry.name === "MainActivity.java") {
        return current;
      }
    }
  }
  return null;
}

function detectPackageName(javaDir, manifestContent) {
  const existingMain = path.join(javaDir, "MainActivity.kt");
  if (fs.existsSync(existingMain)) {
    const match = fs.readFileSync(existingMain, "utf8").match(/^\s*package\s+([A-Za-z0-9_.]+)/m);
    if (match) return match[1];
  }
  const rel = path.relative(javaRoot, javaDir);
  if (rel && !rel.startsWith("..")) {
    return rel.split(path.sep).join(".");
  }
  const manifestPkg = manifestContent.match(/\bpackage="([^"]+)"/);
  return manifestPkg ? manifestPkg[1] : "com.biliup.app";
}

function patchManifest(manifest) {
  let updated = manifest;

  for (const perm of REQUIRED_PERMISSIONS) {
    const needle = `android:name="${perm}"`;
    if (!updated.includes(needle)) {
      const tag = `    <uses-permission android:name="${perm}" />\n`;
      if (updated.includes("<application")) {
        updated = updated.replace(/(<application\b)/, `${tag}\n$1`);
      } else {
        updated = updated.replace("</manifest>", `${tag}</manifest>`);
      }
    }
  }

  if (!updated.includes("android:networkSecurityConfig=")) {
    updated = updated.replace(
      /<application\b([^>]*)>/,
      (full, attrs) =>
        `<application${attrs} android:networkSecurityConfig="@xml/network_security_config">`,
    );
  }

  if (!updated.includes("BiliupForegroundService")) {
    const serviceBlock = [
      "",
      "        <service",
      '            android:name=".BiliupForegroundService"',
      '            android:enabled="true"',
      '            android:exported="false"',
      '            android:foregroundServiceType="dataSync" />',
      "",
    ].join("\n");
    updated = updated.replace("</application>", `${serviceBlock}    </application>`);
  }

  return updated;
}

function copyKotlinWithPackage(srcFile, destFile, pkgName) {
  const source = fs.readFileSync(srcFile, "utf8");
  const patched = source.replace(/^package\s+[A-Za-z0-9_.]+/m, `package ${pkgName}`);
  fs.writeFileSync(destFile, patched, "utf8");
}

function main() {
  if (!fs.existsSync(manifestPath)) {
    console.error(
      `[apply-android-overlays] Missing ${manifestPath}. Run \`npx tauri android init\` first.`,
    );
    process.exit(1);
  }

  fs.mkdirSync(xmlDir, { recursive: true });
  fs.copyFileSync(
    path.join(__dirname, "network_security_config.xml"),
    path.join(xmlDir, "network_security_config.xml"),
  );

  const originalManifest = fs.readFileSync(manifestPath, "utf8");
  const patchedManifest = patchManifest(originalManifest);
  if (patchedManifest !== originalManifest) {
    fs.writeFileSync(manifestPath, patchedManifest, "utf8");
    console.log(`[apply-android-overlays] Patched ${manifestPath}`);
  } else {
    console.log(`[apply-android-overlays] Manifest already up to date: ${manifestPath}`);
  }

  const targetJavaDir =
    (fs.existsSync(javaRoot) && findMainActivityDir(javaRoot)) ||
    path.join(javaRoot, "com", "biliup", "app");
  fs.mkdirSync(targetJavaDir, { recursive: true });

  const pkgName = detectPackageName(targetJavaDir, patchedManifest);
  copyKotlinWithPackage(
    path.join(__dirname, "BiliupForegroundService.kt"),
    path.join(targetJavaDir, "BiliupForegroundService.kt"),
    pkgName,
  );
  copyKotlinWithPackage(
    path.join(__dirname, "MainActivity.kt"),
    path.join(targetJavaDir, "MainActivity.kt"),
    pkgName,
  );

  console.log(`[apply-android-overlays] Installed Kotlin & XML overlays for package ${pkgName}`);
}

main();
