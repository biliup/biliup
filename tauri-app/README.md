# biliup 桌面版与移动版（Tauri v2）

Tauri 壳：在本进程内启动 biliup 服务（`biliup_cli::entry::serve_with_desktop_token`），监听 `127.0.0.1:19159`（被占用时换一个空闲端口），就绪后在 WebView 中打开 WebUI。没有 sidecar 子进程，支持桌面端（Windows / macOS / Linux）与单机移动端（Android / iOS）。

安装包版本手写在 `tauri-app/src-tauri/tauri.conf.json` 的 `version`，发布前须与根目录 `Cargo.toml` 的 `[workspace.package] version`、`tauri-app/package.json` 和 `tauri-app/src-tauri/Cargo.toml` 保持一致。

## 单机架构与数据目录

- **Windows**：程序不在系统盘（`%SystemDrive%`）且可写时使用安装目录；在系统盘上首次启动弹窗让用户选择，选择保存在 `app_config_dir()/desktop.json`。
- **macOS / Linux**：使用 `app_data_dir()`（`desktop.json` 中显式指定 `data_dir` 时优先）。
- **Android**：使用 `app_data_dir()`，并自动创建 `downloads/` 子目录；通过 `BiliupForegroundService`（`dataSync` 前台服务 + `WakeLock`）在锁屏/切后台时保持录制与下载运行；`network_security_config.xml` 默认禁用明文 HTTP，仅放行 `127.0.0.1` 与 `localhost` 回环通信。可选内置 FFmpeg 时支持从 `nativeLibraryDir/libffmpeg.so` 发现（兼容 Android 10+ W^X）。
- **iOS**：优先使用 `document_dir()`（回退至 `app_data_dir()`），并自动创建 `downloads/` 子目录；配合 `Info.plist` 中的 `UIFileSharingEnabled` 与 `LSSupportsOpeningDocumentsInPlace`，下载的视频与录制文件直接显示在 Apple「文件」App 中。
- **IPC 运行时信息**：通过 `get_runtime_info` 命令向 WebUI 暴露 `platform`、`is_mobile`、`data_dir`、`downloads_dir`、`server_port`、`bundled_ffmpeg`。
- **启动页**：`static/index.html` 显示启动加载状态或 `#error=<message>` 错误详情与重试按钮，已适配深浅色模式及移动端安全区域。
- **桌面端 FFmpeg**：发布 workflow 下载与 Dockerfile 同一构建的 BtbN win64 GPL 静态版，放进 `src-tauri/ffmpeg/`，构建时通过 `--config src-tauri/tauri.ffmpeg.conf.json` 打进安装包。

## 本地构建

### 通用前置步骤（仓库根目录）

```bash
npm ci && npm run build   # 生成 out/，biliup-cli 通过 rust-embed 嵌入 WebUI
cd tauri-app && npm ci
```

### 桌面端

```bash
npm run tauri build
```

### Android（APK / AAB）

需要 Java 21、Android SDK/NDK 以及 Rust 目标（`aarch64-linux-android`、`armv7-linux-androideabi`、`x86_64-linux-android`）：

```bash
npx tauri android init --ci
node src-tauri/mobile/android/apply-android-overlays.mjs
npx tauri android build --config src-tauri/tauri.android.conf.json --apk --aab -- --locked
```

> 若未配置签名 keystore，可传入 `--debug` 生成可本地安装调试的 APK。

### iOS（.app / .ipa）

需要 macOS、Xcode 以及 Rust 目标（`aarch64-apple-ios`、`aarch64-apple-ios-sim`）：

```bash
npx tauri ios init --ci
node src-tauri/mobile/ios/apply-ios-overlays.mjs
npx tauri ios build --config src-tauri/tauri.ios.conf.json -- --locked
```
