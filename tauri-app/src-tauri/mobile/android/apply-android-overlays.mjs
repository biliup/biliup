#!/usr/bin/env node
/**
 * Idempotently applies biliup Android native overlays to `gen/android/` after
 * running `tauri android init`.
 *
 * Usage:
 *   node tauri-app/src-tauri/mobile/android/apply-android-overlays.mjs
 *
 * Optional env override for testing:
 *   BILIUP_SRC_TAURI_DIR=/path/to/scratch/src-tauri
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcTauriDir = process.env.BILIUP_SRC_TAURI_DIR
  ? path.resolve(process.env.BILIUP_SRC_TAURI_DIR)
  : path.resolve(__dirname, "..", "..");
const androidDir = path.join(srcTauriDir, "gen", "android");
const appDir = path.join(androidDir, "app");
const appMainDir = path.join(appDir, "src", "main");
const manifestPath = path.join(appMainDir, "AndroidManifest.xml");
const buildGradlePath = path.join(appDir, "build.gradle.kts");
const proguardPath = path.join(appDir, "proguard-rules.pro");
const xmlDir = path.join(appMainDir, "res", "xml");
const javaRoot = path.join(appMainDir, "java");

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

function patchBuildGradle(gradle) {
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

  const originalGradle = fs.readFileSync(buildGradlePath, "utf8");
  const patchedGradle = patchBuildGradle(originalGradle);
  if (patchedGradle !== originalGradle) {
    fs.writeFileSync(buildGradlePath, patchedGradle, "utf8");
    console.log(`[apply-android-overlays] Patched ${buildGradlePath}`);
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
