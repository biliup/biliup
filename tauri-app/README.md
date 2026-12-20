# biliup 桌面版与移动版（Tauri v2）

Tauri 壳：在本进程内启动 biliup 服务（`biliup_cli::entry::serve_with_desktop_token`），监听 `127.0.0.1:19159`（被占用时换一个空闲端口），就绪后在 WebView 中打开 WebUI。没有 sidecar 子进程，支持桌面端（Windows / macOS / Linux）与单机移动端（Android / iOS）。

安装包版本手写在 `tauri-app/src-tauri/tauri.conf.json` 的 `version`，发布前须与根目录 `Cargo.toml` 的 `[workspace.package] version`、`tauri-app/package.json` 和 `tauri-app/src-tauri/Cargo.toml` 保持一致。

## 单机架构与数据目录

- **Windows**：程序不在系统盘（`%SystemDrive%`）且可写时使用安装目录；在系统盘上首次启动弹窗让用户选择，选择保存在 `app_config_dir()/desktop.json`。
- **macOS / Linux**：使用 `app_data_dir()`（`desktop.json` 中显式指定 `data_dir` 时优先）。
- **Android**：使用 `app_data_dir()`，并自动创建 `downloads/` 子目录；通过 `BiliupForegroundService`（`dataSync` 前台服务 + 定时刷新的有界 `WakeLock` + 通知栏「停止后台保活」按钮 + API 35+ `onTimeout` 清理）在锁屏/切后台时保持录制与下载运行；`network_security_config.xml` 默认禁用明文 HTTP，仅放行 `127.0.0.1` 与 `localhost` 回环通信；`MainActivity.onCreate` 在启动 Rust 运行时之前通过 JNI 初始化 `rustls-platform-verifier`，并内置回环下载流写入 `MediaStore.Downloads`（API 29+）或应用专属下载目录（API 24–28）。可选内置 FFmpeg 时支持从 `nativeLibraryDir/libffmpeg.so` 发现（兼容 Android 10+ W^X；如打包可执行 `libffmpeg.so` 需开启 `jniLibs.useLegacyPackaging = true`）。
- **iOS**：私有状态数据（`cookies.json`、`data/data.sqlite3`、日志）严格存放在私有 `app_data_dir()`（`Library/Application Support`，不暴露给外部）；仅用户下载/录制导出目录 `downloads_dir` 映射至 `document_dir()`（回退至 `data_dir/downloads`），配合 `Info.plist` 中的 `UIFileSharingEnabled` 与 `LSSupportsOpeningDocumentsInPlace` 安全地在 Apple「文件」App 中访问用户下载内容。
- **本地启动页 IPC**：`get_runtime_info` 与 `retry_startup` 为仅限本地启动页（`tauri://localhost` / `http://tauri.localhost`）调用的 Tauri IPC 命令；`http://127.0.0.1:<port>/` 上的 WebUI 刻意不授予特权 Tauri IPC 能力，全部业务 API 经由带会话鉴权的回环 HTTP 完成。
- **启动页**：`static/index.html` 显示启动加载状态或 `#error=<message>` 错误详情与「重新加载」按钮（调用 `retry_startup` 重新启动内置服务），已适配深浅色模式及移动端安全区域。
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

需要 Java 21、Android SDK（Platform `android-36`、Build-Tools `36.0.0`）/ NDK 以及 Rust 目标（`aarch64-linux-android`、`armv7-linux-androideabi`、`x86_64-linux-android`）：

```bash
npx tauri android init --ci --skip-targets-install
node src-tauri/mobile/android/apply-android-overlays.mjs
npx tauri android build --config src-tauri/tauri.android.conf.json --target aarch64 --target armv7 --target x86_64 --apk --aab -- --locked
```

> 若未配置签名 keystore（`gen/android/keystore.properties`），可传入 `--debug` 生成可本地安装调试的 APK。正式 Release 仅会上传已完成签名的产物。

### iOS（.app / .ipa）

需要 macOS、Xcode 以及 Rust 目标（`aarch64-apple-ios`、`aarch64-apple-ios-sim`）：

```bash
npx tauri ios init --ci --skip-targets-install
node src-tauri/mobile/ios/apply-ios-overlays.mjs
npx tauri ios build --config src-tauri/tauri.ios.conf.json -- --locked
```
