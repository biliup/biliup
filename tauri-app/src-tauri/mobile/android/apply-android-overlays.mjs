#!/usr/bin/env node
/**
 * Idempotently applies biliup Android native overlays to `gen/android/` after
 * running `tauri android init`.
 *
 * Usage:
 *   node tauri-app/src-tauri/mobile/android/apply-android-overlays.mjs
 *
 * Optional env overrides for testing:
 *   BILIUP_SRC_TAURI_DIR=/path/to/scratch/src-tauri
 *   BILIUP_RENDER_FONTS_DIR=/path/to/render-tools/fonts
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcTauriDir = process.env.BILIUP_SRC_TAURI_DIR
  ? path.resolve(process.env.BILIUP_SRC_TAURI_DIR)
  : path.resolve(__dirname, "..", "..");
const renderFontsSourceDir = process.env.BILIUP_RENDER_FONTS_DIR
  ? path.resolve(process.env.BILIUP_RENDER_FONTS_DIR)
  : path.resolve(__dirname, "..", "..", "..", "..", "crates", "biliup-cli", "assets", "render-tools", "fonts");
const androidDir = path.join(srcTauriDir, "gen", "android");
const appDir = path.join(androidDir, "app");
const appMainDir = path.join(appDir, "src", "main");
const manifestPath = path.join(appMainDir, "AndroidManifest.xml");
const buildGradlePath = path.join(appDir, "build.gradle.kts");
const proguardPath = path.join(appDir, "proguard-rules.pro");
const xmlDir = path.join(appMainDir, "res", "xml");
const javaRoot = path.join(appMainDir, "java");
const jniLibsDir = path.join(appMainDir, "jniLibs");
const assetsFontsDir = path.join(appMainDir, "assets", "render-tools", "fonts");

const FALLBACK_PERMISSIONS = [
  "android.permission.INTERNET",
  "android.permission.ACCESS_NETWORK_STATE",
  "android.permission.FOREGROUND_SERVICE",
  "android.permission.FOREGROUND_SERVICE_DATA_SYNC",
  "android.permission.WAKE_LOCK",
  "android.permission.POST_NOTIFICATIONS",
];

function readRequiredPermissions(patchManifestPath) {
  if (!fs.existsSync(patchManifestPath)) {
    throw new Error(`Missing manifest overlay template: ${patchManifestPath}`);
  }
  const content = fs.readFileSync(patchManifestPath, "utf8");
  const perms = [];
  const pattern = /<uses-permission\s+android:name="([^"]+)"\s*\/>/g;
  for (const match of content.matchAll(pattern)) {
    if (!perms.includes(match[1])) {
      perms.push(match[1]);
    }
  }
  return perms.length > 0 ? perms : FALLBACK_PERMISSIONS;
}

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

function patchManifest(manifest, requiredPermissions) {
  let updated = manifest;

  for (const perm of requiredPermissions) {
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
      (_full, attrs) =>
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

function replaceOrInsertMarkedBlock(content, beginMarker, endMarker, block, insertFn) {
  const startIdx = content.indexOf(beginMarker);
  if (startIdx !== -1) {
    const endIdx = content.indexOf(endMarker, startIdx);
    if (endIdx === -1) {
      throw new Error(`Found ${beginMarker} without matching ${endMarker}`);
    }
    const lineStart = content.lastIndexOf("\n", startIdx) + 1;
    const afterEnd = endIdx + endMarker.length;
    return `${content.slice(0, lineStart)}${block}${content.slice(afterEnd)}`;
  }
  return insertFn(content, block);
}

function removeMarkedBlock(content, beginMarker, endMarker) {
  const startIdx = content.indexOf(beginMarker);
  if (startIdx === -1) {
    return content;
  }
  const endIdx = content.indexOf(endMarker, startIdx);
  if (endIdx === -1) {
    throw new Error(`Found ${beginMarker} without matching ${endMarker}`);
  }
  const lineStart = content.lastIndexOf("\n", startIdx) + 1;
  let afterEnd = endIdx + endMarker.length;
  if (content.startsWith("\r\n", afterEnd)) {
    afterEnd += 2;
  } else if (content.startsWith("\n", afterEnd)) {
    afterEnd += 1;
  }
  return `${content.slice(0, lineStart)}${content.slice(afterEnd)}`;
}

function hasBundledAndroidFfmpeg(rootDir) {
  if (!fs.existsSync(rootDir)) {
    return false;
  }
  const stack = [rootDir];
  while (stack.length > 0) {
    const current = stack.pop();
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const fullPath = path.join(current, entry.name);
      if (entry.isDirectory()) {
        stack.push(fullPath);
      } else if (entry.isFile() && entry.name === "libffmpeg.so") {
        return true;
      }
    }
  }
  return false;
}

function filesAreIdentical(srcPath, destPath, srcSize) {
  if (!fs.existsSync(destPath)) {
    return false;
  }
  const destStat = fs.statSync(destPath);
  if (!destStat.isFile() || destStat.size !== srcSize) {
    return false;
  }
  return fs.readFileSync(srcPath).equals(fs.readFileSync(destPath));
}

function syncBundledRenderFonts(sourceDir, destDir) {
  if (!fs.existsSync(sourceDir) || !fs.statSync(sourceDir).isDirectory()) {
    const removedStale = fs.existsSync(destDir);
    if (removedStale) {
      fs.rmSync(destDir, { recursive: true, force: true });
    }
    return { bundledFonts: 0, bundledFiles: 0, copiedFiles: 0, removedStale };
  }

  const entries = fs
    .readdirSync(sourceDir, { withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) => entry.name)
    .sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));

  const fontFiles = entries.filter((name) => /\.(otf|ttf|ttc)$/i.test(name));
  if (fontFiles.length === 0) {
    const removedStale = fs.existsSync(destDir);
    if (removedStale) {
      fs.rmSync(destDir, { recursive: true, force: true });
    }
    return { bundledFonts: 0, bundledFiles: 0, copiedFiles: 0, removedStale };
  }

  const selectedFiles = entries.filter(
    (name) =>
      /\.(otf|ttf|ttc)$/i.test(name) ||
      (/\.txt$/i.test(name) && name.toLowerCase() !== "manifest.txt"),
  );
  const selectedSet = new Set(selectedFiles);

  fs.mkdirSync(destDir, { recursive: true });

  for (const existing of fs.readdirSync(destDir, { withFileTypes: true })) {
    if (existing.name === "manifest.txt") {
      continue;
    }
    if (!existing.isFile() || !selectedSet.has(existing.name)) {
      fs.rmSync(path.join(destDir, existing.name), { recursive: true, force: true });
    }
  }

  let copiedFiles = 0;
  const manifestLines = [];
  for (const name of selectedFiles) {
    const srcPath = path.join(sourceDir, name);
    const destPath = path.join(destDir, name);
    const srcSize = fs.statSync(srcPath).size;
    if (!filesAreIdentical(srcPath, destPath, srcSize)) {
      fs.copyFileSync(srcPath, destPath);
      copiedFiles += 1;
    }
    manifestLines.push(`${name}\t${srcSize}\n`);
  }

  const manifestContent = manifestLines.join("");
  const manifestOutPath = path.join(destDir, "manifest.txt");
  const existingManifest = fs.existsSync(manifestOutPath)
    ? fs.readFileSync(manifestOutPath, "utf8")
    : null;
  if (existingManifest !== manifestContent) {
    fs.writeFileSync(manifestOutPath, manifestContent, "utf8");
  }

  return {
    bundledFonts: fontFiles.length,
    bundledFiles: selectedFiles.length,
    copiedFiles,
    removedStale: false,
  };
}

function ensureGradleImport(content, importLine) {
  if (content.includes(importLine)) {
    return content;
  }
  const lastImportMatch = [...content.matchAll(/^import\s+[^\r\n]+$/gm)].at(-1);
  if (lastImportMatch) {
    const insertAt = lastImportMatch.index + lastImportMatch[0].length;
    return `${content.slice(0, insertAt)}\n${importLine}${content.slice(insertAt)}`;
  }
  return `${importLine}\n${content}`;
}

function patchBuildGradle(gradle, { useLegacyJniPackaging = false } = {}) {
  let updated = gradle;

  updated = ensureGradleImport(updated, "import java.util.Properties");
  updated = ensureGradleImport(updated, "import java.io.File");
  updated = ensureGradleImport(updated, "import groovy.json.JsonSlurper");

  const keystoreLoaderBlock = [
    "// BEGIN biliup-android-overlay-keystore",
    'val keystorePropertiesFile = rootProject.file("keystore.properties")',
    "val keystoreProperties = Properties().apply {",
    "    if (keystorePropertiesFile.exists()) {",
    "        keystorePropertiesFile.inputStream().use { load(it) }",
    "    }",
    "}",
    "// END biliup-android-overlay-keystore",
  ].join("\n");

  updated = replaceOrInsertMarkedBlock(
    updated,
    "// BEGIN biliup-android-overlay-keystore",
    "// END biliup-android-overlay-keystore",
    keystoreLoaderBlock,
    (text, block) => {
      if (!/^android\s*\{/m.test(text)) {
        throw new Error("Unable to locate `android {` block in app/build.gradle.kts");
      }
      return text.replace(/^android\s*\{/m, `${block}\n\nandroid {`);
    },
  );

  const signingConfigBlock = [
    "    // BEGIN biliup-android-overlay-signing-config",
    "    signingConfigs {",
    '        create("release") {',
    "            if (keystorePropertiesFile.exists()) {",
    '                val storeFilePath = keystoreProperties.getProperty("storeFile")',
    "                if (!storeFilePath.isNullOrBlank()) {",
    "                    storeFile = rootProject.file(storeFilePath)",
    "                }",
    '                val resolvedStorePassword = keystoreProperties.getProperty("storePassword")',
    '                    ?: keystoreProperties.getProperty("password")',
    "                storePassword = resolvedStorePassword",
    '                keyAlias = keystoreProperties.getProperty("keyAlias")',
    '                keyPassword = keystoreProperties.getProperty("keyPassword")',
    "                    ?.takeIf { it.isNotBlank() }",
    "                    ?: resolvedStorePassword",
    "            }",
    "        }",
    "    }",
    "    // END biliup-android-overlay-signing-config",
  ].join("\n");

  updated = replaceOrInsertMarkedBlock(
    updated,
    "// BEGIN biliup-android-overlay-signing-config",
    "// END biliup-android-overlay-signing-config",
    signingConfigBlock,
    (text, block) => {
      if (!/^\s*buildTypes\s*\{/m.test(text)) {
        throw new Error("Unable to locate `buildTypes {` block in app/build.gradle.kts");
      }
      return text.replace(/^(\s*buildTypes\s*\{)/m, `${block}\n$1`);
    },
  );

  // Android 10+ W^X only lets us execve() an optional bundled `libffmpeg.so`
  // when AGP extracts jniLibs into `nativeLibraryDir`. Enable legacy jniLibs
  // packaging only when `libffmpeg.so` is actually present so standard APKs
  // retain modern uncompressed in-APK `.so` packaging.
  const packagingBegin = "// BEGIN biliup-android-overlay-packaging";
  const packagingEnd = "// END biliup-android-overlay-packaging";
  if (useLegacyJniPackaging) {
    const packagingBlock = [
      `    ${packagingBegin}`,
      "    packaging {",
      "        jniLibs {",
      "            useLegacyPackaging = true",
      "        }",
      "    }",
      `    ${packagingEnd}`,
    ].join("\n");
    updated = replaceOrInsertMarkedBlock(
      updated,
      packagingBegin,
      packagingEnd,
      packagingBlock,
      (text, block) => {
        if (!/^\s*buildTypes\s*\{/m.test(text)) {
          throw new Error("Unable to locate `buildTypes {` block in app/build.gradle.kts");
        }
        return text.replace(/^(\s*buildTypes\s*\{)/m, `${block}\n$1`);
      },
    );
  } else {
    updated = removeMarkedBlock(updated, packagingBegin, packagingEnd);
  }

  const releaseSigningBlock = [
    "            // BEGIN biliup-android-overlay-release-signing",
    "            if (keystorePropertiesFile.exists()) {",
    '                signingConfig = signingConfigs.getByName("release")',
    "            }",
    "            // END biliup-android-overlay-release-signing",
  ].join("\n");

  updated = replaceOrInsertMarkedBlock(
    updated,
    "// BEGIN biliup-android-overlay-release-signing",
    "// END biliup-android-overlay-release-signing",
    releaseSigningBlock,
    (text, block) => {
      const releasePattern = /(getByName\(\s*"release"\s*\)\s*\{)/;
      if (!releasePattern.test(text)) {
        throw new Error('Unable to locate `getByName("release") {` in app/build.gradle.kts');
      }
      return text.replace(releasePattern, `$1\n${block}`);
    },
  );

  const rustlsMavenBlock = [
    "// BEGIN biliup-android-overlay-rustls-maven",
    "fun findRustlsPlatformVerifierMavenDir(): File {",
    '    val srcTauriDir = File(project.rootDir, "../..").canonicalFile',
    '    val manifestFile = File(srcTauriDir, "Cargo.toml")',
    "    val metadataJson = providers.exec {",
    "        workingDir = srcTauriDir",
    "        commandLine(",
    '            "cargo",',
    '            "metadata",',
    '            "--format-version",',
    '            "1",',
    '            "--filter-platform",',
    '            "aarch64-linux-android",',
    '            "--manifest-path",',
    "            manifestFile.absolutePath,",
    "        )",
    "    }.standardOutput.asText.get()",
    "    val metadata = JsonSlurper().parseText(metadataJson) as Map<*, *>",
    '    val packages = metadata["packages"] as List<*>',
    "    val verifierPkg = packages.firstOrNull {",
    '        (it as? Map<*, *>)?.get("name") == "rustls-platform-verifier-android"',
    '    } as? Map<*, *> ?: error("rustls-platform-verifier-android not found in cargo metadata")',
    '    val verifierManifest = File(verifierPkg["manifest_path"] as String)',
    '    return File(verifierManifest.parentFile, "maven")',
    "}",
    "",
    "repositories {",
    "    maven {",
    "        url = uri(findRustlsPlatformVerifierMavenDir())",
    "        metadataSources {",
    "            mavenPom()",
    "            artifact()",
    "        }",
    "    }",
    "}",
    "// END biliup-android-overlay-rustls-maven",
  ].join("\n");

  updated = replaceOrInsertMarkedBlock(
    updated,
    "// BEGIN biliup-android-overlay-rustls-maven",
    "// END biliup-android-overlay-rustls-maven",
    rustlsMavenBlock,
    (text, block) => {
      if (!/^dependencies\s*\{/m.test(text)) {
        throw new Error("Unable to locate `dependencies {` block in app/build.gradle.kts");
      }
      return text.replace(/^dependencies\s*\{/m, `${block}\n\ndependencies {`);
    },
  );

  const verifierDep = 'implementation("rustls:rustls-platform-verifier:latest.release")';
  if (!updated.includes(verifierDep)) {
    const depPattern = /^(dependencies\s*\{)/m;
    if (!depPattern.test(updated)) {
      throw new Error("Unable to locate `dependencies {` block in app/build.gradle.kts");
    }
    updated = updated.replace(depPattern, `$1\n    ${verifierDep}`);
  }

  return updated;
}

function patchProguardRules(existing, pkgName) {
  const beginMarker = "# BEGIN biliup-android-overlay-proguard";
  const endMarker = "# END biliup-android-overlay-proguard";
  const block = [
    beginMarker,
    "-keepattributes *Annotation*",
    "-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }",
    `-keep class ${pkgName}.MainActivity { native <methods>; }`,
    "-keepclassmembers class * {",
    "    @android.webkit.JavascriptInterface <methods>;",
    "}",
    endMarker,
  ].join("\n");

  const updated = replaceOrInsertMarkedBlock(existing, beginMarker, endMarker, block, (text, blk) => {
    const trimmed = text.trimEnd();
    return trimmed.length > 0 ? `${trimmed}\n\n${blk}\n` : `${blk}\n`;
  });
  return updated.endsWith("\n") ? updated : `${updated}\n`;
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
  if (!fs.existsSync(buildGradlePath)) {
    console.error(
      `[apply-android-overlays] Missing ${buildGradlePath}. Run \`npx tauri android init\` first.`,
    );
    process.exit(1);
  }

  const networkSecuritySrc = path.join(__dirname, "network_security_config.xml");
  if (!fs.existsSync(networkSecuritySrc)) {
    console.error(`[apply-android-overlays] Missing ${networkSecuritySrc}`);
    process.exit(1);
  }

  const requiredPermissions = readRequiredPermissions(
    path.join(__dirname, "AndroidManifest.patch.xml"),
  );

  fs.mkdirSync(xmlDir, { recursive: true });
  fs.copyFileSync(networkSecuritySrc, path.join(xmlDir, "network_security_config.xml"));

  const originalManifest = fs.readFileSync(manifestPath, "utf8");
  const patchedManifest = patchManifest(originalManifest, requiredPermissions);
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

  const fontSync = syncBundledRenderFonts(renderFontsSourceDir, assetsFontsDir);
  if (fontSync.bundledFonts > 0) {
    console.log(
      `[apply-android-overlays] Bundled ${fontSync.bundledFonts} render font(s) (${fontSync.bundledFiles} asset files, ${fontSync.copiedFiles} updated) into ${assetsFontsDir}`,
    );
  } else {
    console.log(
      `[apply-android-overlays] No render fonts (*.otf/*.ttf) found in ${renderFontsSourceDir}; skipping Android font asset bundling`,
    );
  }

  const useLegacyJniPackaging = hasBundledAndroidFfmpeg(jniLibsDir);
  const originalGradle = fs.readFileSync(buildGradlePath, "utf8");
  const patchedGradle = patchBuildGradle(originalGradle, { useLegacyJniPackaging });
  if (patchedGradle !== originalGradle) {
    fs.writeFileSync(buildGradlePath, patchedGradle, "utf8");
    console.log(
      `[apply-android-overlays] Patched ${buildGradlePath}${useLegacyJniPackaging ? " (enabled jniLibs.useLegacyPackaging for bundled libffmpeg.so)" : ""}`,
    );
  } else {
    console.log(`[apply-android-overlays] Gradle config already up to date: ${buildGradlePath}`);
  }

  const originalProguard = fs.existsSync(proguardPath)
    ? fs.readFileSync(proguardPath, "utf8")
    : "";
  const patchedProguard = patchProguardRules(originalProguard, pkgName);
  if (patchedProguard !== originalProguard) {
    fs.writeFileSync(proguardPath, patchedProguard, "utf8");
    console.log(`[apply-android-overlays] Patched ${proguardPath}`);
  } else {
    console.log(`[apply-android-overlays] ProGuard rules already up to date: ${proguardPath}`);
  }

  console.log(
    `[apply-android-overlays] Installed Kotlin, XML, Gradle, and ProGuard overlays for package ${pkgName}`,
  );
}

main();
