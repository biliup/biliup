//! An isolated headless Chromium process for the shared preview/export layout code.
//! No Electron, user browser profile, Node runtime, or external page/network is used.
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};
use tokio_util::sync::CancellationToken;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub struct Browser {
    child: ManagedChild,
    profile: ManagedProfile,
    socket: Socket,
    seq: u64,
    cancel: CancellationToken,
    media: Option<super::super::graphic_media::ProjectFrames>,
    context: Option<u64>,
    main_frame: Option<String>,
}

pub fn executable() -> Result<PathBuf, String> {
    if !crate::tools::can_spawn_subprocesses() {
        return Err(
            "视频编辑器最终导出需要桌面端/服务端的 Chromium 与 FFmpeg，iOS 沙盒不支持启动外部浏览器"
                .into(),
        );
    }
    if let Some(path) = std::env::var_os("BILIUP_EDITOR_BROWSER") {
        let path = PathBuf::from(path);
        return path
            .is_file()
            .then_some(path)
            .ok_or("BILIUP_EDITOR_BROWSER 指定的浏览器不存在".into());
    }
    let mut paths = vec![];
    for root in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
        if let Some(root) = std::env::var_os(root) {
            for suffix in [
                "Google/Chrome/Application/chrome.exe",
                "Microsoft/Edge/Application/msedge.exe",
                "Chromium/Application/chrome.exe",
            ] {
                paths.push(PathBuf::from(&root).join(suffix));
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for file in [
                "chromium",
                "chromium-browser",
                "google-chrome",
                "google-chrome-stable",
                "chrome.exe",
                "msedge.exe",
            ] {
                paths.push(dir.join(file));
            }
        }
    }
    paths.into_iter().find(|path| path.is_file()).ok_or(
        "工程导出需要 Chromium、Chrome 或 Edge；可通过 BILIUP_EDITOR_BROWSER 指定可执行文件".into(),
    )
}

#[derive(Debug, Clone, Copy)]
struct LaunchEnv<'a> {
    is_linux: bool,
    in_container: bool,
    is_root: bool,
    no_sandbox_env: Option<&'a str>,
}

fn in_linux_container_at(dockerenv: &Path, containerenv: &Path) -> bool {
    dockerenv.exists() || containerenv.exists()
}

fn running_as_root() -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `geteuid` is an async-signal-safe POSIX query with no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn env_truthy(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn should_disable_sandbox(env: LaunchEnv<'_>) -> bool {
    env_truthy(env.no_sandbox_env) || (env.is_linux && (env.in_container || env.is_root))
}

fn launch_args(user_data_dir: &Path, env: LaunchEnv<'_>) -> Vec<String> {
    let mut args = vec![
        "--headless=new".to_string(),
        "--enable-gpu".to_string(),
        "--remote-debugging-port=0".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-component-update".to_string(),
        "--disable-sync".to_string(),
        "--disable-extensions".to_string(),
        "--no-proxy-server".to_string(),
    ];
    if env.is_linux {
        args.push("--disable-dev-shm-usage".to_string());
    }
    if should_disable_sandbox(env) {
        args.push("--no-sandbox".to_string());
    }
    args.push(format!("--user-data-dir={}", user_data_dir.display()));
    args.push("about:blank".to_string());
    args
}

impl Browser {
    pub async fn launch(cancel: &CancellationToken) -> Result<Self, String> {
        let profile = tempfile::Builder::new()
            .prefix("biliup-editor-render-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let no_sandbox_env = std::env::var_os("BILIUP_EDITOR_BROWSER_NO_SANDBOX");
        let no_sandbox_env = no_sandbox_env.as_deref().map(|v| v.to_string_lossy());
        let is_linux = cfg!(target_os = "linux");
        let env = LaunchEnv {
            is_linux,
            in_container: is_linux
                && in_linux_container_at(
                    Path::new("/.dockerenv"),
                    Path::new("/run/.containerenv"),
                ),
            is_root: running_as_root(),
            no_sandbox_env: no_sandbox_env.as_deref(),
        };
        let mut command = Command::new(executable()?);
        command
            .args(launch_args(profile.path(), env))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut child = command
            .spawn()
            .map_err(|e| format!("启动工程渲染器失败：{e}"))?;
        let _ = &mut child;
        Self::connect_spawned(child, profile, cancel, Duration::from_secs(30)).await
    }

    pub(super) async fn connect_spawned(
        child: Child,
        profile: tempfile::TempDir,
        cancel: &CancellationToken,
        startup_timeout: Duration,
    ) -> Result<Self, String> {
        let mut child = ManagedChild::new(child);
        let mut profile = ManagedProfile::new(profile);
        let connect = async {
            let client = biliup::http_client_builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .map_err(|e| e.to_string())?;
            loop {
                if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                    return Err(format!("工程渲染器提前退出：{status}"));
                }
                if let Ok(text) =
                    tokio::fs::read_to_string(profile.path().join("DevToolsActivePort")).await
                    && let Some(port) = text.lines().next().and_then(|p| p.parse::<u16>().ok())
                {
                    let targets: Value = client
                        .get(format!("http://127.0.0.1:{port}/json/list"))
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .json()
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(url) = targets
                        .as_array()
                        .and_then(|pages| pages.iter().find(|p| p["type"] == "page"))
                        .and_then(|page| page["webSocketDebuggerUrl"].as_str())
                    {
                        return tokio_tungstenite::connect_async(url)
                            .await
                            .map(|(socket, _)| socket)
                            .map_err(|e| e.to_string());
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let connect_result = tokio::select! {
            _ = cancel.cancelled() => Err("导出已取消".to_string()),
            result = tokio::time::timeout(startup_timeout, connect) => match result {
                Ok(inner) => inner,
                Err(_) => Err("启动渲染器超时".to_string()),
            },
        };
        let socket = match connect_result {
            Ok(socket) => socket,
            Err(err) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                profile.close_async().await;
                return Err(err);
            }
        };
        let mut browser = Self {
            child,
            profile,
            socket,
            seq: 0,
            cancel: cancel.clone(),
            media: None,
            context: None,
            main_frame: None,
        };
        let init = async {
            browser.call("Page.enable", json!({})).await?;
            browser.main_frame =
                browser.call("Page.getFrameTree", json!({})).await?["frameTree"]["frame"]["id"]
                    .as_str()
                    .map(str::to_string);
            browser.call("Runtime.enable", json!({})).await?;
            browser
                .call(
                    "Runtime.addBinding",
                    json!({"name":"__biliup_graphic_media"}),
                )
                .await?;
            // Block requests at the protocol level as well as the page CSP. Only embedded data is drawn.
            browser
                .call("Fetch.enable", json!({"patterns":[{"urlPattern":"*"}]}))
                .await?;
            // A synthetic secure origin enables WebGPU without contacting a server or disabling security.
            browser
                .call(
                    "Page.navigate",
                    json!({"url":"https://biliup-editor.invalid/"}),
                )
                .await?;
            browser.eval("new Promise(resolve => document.readyState === 'complete' ? resolve(true) : window.addEventListener('load', () => resolve(true), {once:true}))").await?;
            browser
                .call(
                    "Emulation.setDefaultBackgroundColorOverride",
                    json!({"color":{"r":0,"g":0,"b":0,"a":0}}),
                )
                .await?;
            static EXPORT_RUNTIME: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
                crate::server::workbench::editor::decompress_brotli_str(include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../build/editor-assets/export-runtime.js.br"
                )))
            });
            browser.eval(&EXPORT_RUNTIME).await?;
            Ok::<(), String>(())
        }
        .await;
        if let Err(err) = init {
            browser.close().await;
            return Err(err);
        }
        Ok(browser)
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.seq += 1;
        let id = self.seq;
        self.socket
            .send(Message::Text(
                json!({"id":id,"method":method,"params":params})
                    .to_string()
                    .into(),
            ))
            .await
            .map_err(|e| e.to_string())?;
        let receive = async {
            let mut media_requests = 0;
            while let Some(message) = self.socket.next().await {
                let message = message.map_err(|e| e.to_string())?;
                let Message::Text(message) = message else {
                    continue;
                };
                let value: Value = serde_json::from_str(&message).map_err(|e| e.to_string())?;
                if value["method"] == "Runtime.executionContextCreated" {
                    let context = &value["params"]["context"];
                    if context["origin"] == "https://biliup-editor.invalid"
                        && context["auxData"]["isDefault"] == true
                        && context["auxData"]["frameId"].as_str() == self.main_frame.as_deref()
                    {
                        self.context = context["id"].as_u64();
                    }
                } else if value["method"] == "Runtime.bindingCalled"
                    && value["params"]["name"] == "__biliup_graphic_media"
                {
                    if self.context.is_none()
                        || value["params"]["executionContextId"].as_u64() != self.context
                    {
                        continue;
                    }
                    let Some(payload) = value["params"]["payload"]
                        .as_str()
                        .filter(|s| s.len() <= 2048)
                    else {
                        continue;
                    };
                    let Ok(payload) = serde_json::from_str::<Value>(payload) else {
                        continue;
                    };
                    let Some(seq) = payload["seq"]
                        .as_u64()
                        .filter(|v| *v <= 9_007_199_254_740_991)
                    else {
                        continue;
                    };
                    media_requests += 1;
                    let result = async {
                        if media_requests > 64 {
                            return Err("单帧请求的素材数量超过限制".to_string());
                        }
                        let request: super::super::graphic_media::Request =
                            serde_json::from_value(payload["request"].clone())
                                .map_err(|_| "图形素材请求无效")?;
                        let media = self.media.as_ref().ok_or("此图形没有关联工程素材")?;
                        media.picture(&request, &self.cancel).await
                    }
                    .await;
                    let reply = match result {
                        Ok(p) => {
                            json!({"bytes":STANDARD.encode(p.bytes.as_slice()),"type":p.mime,"width":p.width,"height":p.height})
                        }
                        Err(error) => json!({"error":error}),
                    };
                    self.seq += 1;
                    self.socket.send(Message::Text(json!({"id":self.seq,"method":"Runtime.evaluate","params":{"expression":format!("BiliupExport.graphicMediaReply({seq},{reply})"),"awaitPromise":false,"returnByValue":true}}).to_string().into())).await.map_err(|e|e.to_string())?;
                } else if value["method"] == "Fetch.requestPaused" {
                    self.seq += 1;
                    let request = &value["params"];
                    let (method, params) = if request["request"]["url"]
                        == "https://biliup-editor.invalid/"
                        && request["resourceType"] == "Document"
                    {
                        (
                            "Fetch.fulfillRequest",
                            json!({"requestId":request["requestId"],"responseCode":200,"responseHeaders":[{"name":"Content-Type","value":"text/html; charset=utf-8"}],"body":STANDARD.encode("<!doctype html><html><head></head><body></body></html>")}),
                        )
                    } else {
                        (
                            "Fetch.failRequest",
                            json!({"requestId":request["requestId"],"errorReason":"BlockedByClient"}),
                        )
                    };
                    self.socket
                        .send(Message::Text(
                            json!({"id":self.seq,"method":method,"params":params})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .map_err(|e| e.to_string())?;
                } else if value["id"] == id {
                    if !value["error"].is_null() {
                        return Err(format!("渲染器命令失败：{}", value["error"]));
                    }
                    return Ok(value["result"].clone());
                }
            }
            Err("工程渲染器已断开".into())
        };
        let cancel = self.cancel.clone();
        tokio::select! {
            _ = cancel.cancelled() => Err("导出已取消".into()),
            result = tokio::time::timeout(Duration::from_secs(60), receive) => result.map_err(|_| "工程渲染器无响应".to_string())?,
        }
    }

    pub async fn eval(&mut self, expression: &str) -> Result<Value, String> {
        let value = self
            .call(
                "Runtime.evaluate",
                json!({"expression":expression,"awaitPromise":true,"returnByValue":true}),
            )
            .await?;
        if !value["exceptionDetails"].is_null() {
            return Err(value["exceptionDetails"]["exception"]["description"]
                .as_str()
                .unwrap_or("工程渲染计算失败")
                .into());
        }
        Ok(value["result"]["value"].clone())
    }

    pub async fn viewport(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width":width,"height":height,"deviceScaleFactor":1,"mobile":false}),
        )
        .await?;
        Ok(())
    }
    pub fn media(&mut self, project: &Value, paths: &std::collections::BTreeMap<String, String>) {
        self.media = Some(super::super::graphic_media::ProjectFrames::new(
            project, paths,
        ));
    }
}

pub(super) struct ManagedChild(Option<Child>);

impl ManagedChild {
    pub(super) fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.0.as_mut() {
            Some(child) => {
                let status = child.try_wait()?;
                if status.is_some() {
                    self.0 = None;
                }
                Ok(status)
            }
            None => Ok(None),
        }
    }

    async fn kill(&mut self) -> std::io::Result<()> {
        match self.0.as_mut() {
            Some(child) => child.kill().await,
            None => Ok(()),
        }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let Some(mut child) = self.0.take() else {
            return Err(std::io::Error::other("child already exited"));
        };
        child.wait().await
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = child.start_kill();
        for _ in 0..200 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

pub(super) struct ManagedProfile(Option<tempfile::TempDir>);

impl ManagedProfile {
    pub(super) fn new(dir: tempfile::TempDir) -> Self {
        Self(Some(dir))
    }

    fn path(&self) -> &std::path::Path {
        self.0
            .as_ref()
            .expect("browser profile active while running")
            .path()
    }

    async fn close_async(&mut self) {
        let Some(dir) = self.0.take() else {
            return;
        };
        let path = dir.keep();
        for attempt in 0..20 {
            match tokio::fs::remove_dir_all(&path).await {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) if attempt < 19 => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(_) => return,
            }
        }
    }

    fn close(mut self) -> std::io::Result<()> {
        self.remove_sync()
    }

    fn remove_sync(&mut self) -> std::io::Result<()> {
        let Some(dir) = self.0.take() else {
            return Ok(());
        };
        let path = dir.keep();
        for attempt in 0..20 {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(_) if attempt < 19 => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl Drop for ManagedProfile {
    fn drop(&mut self) {
        let _ = self.remove_sync();
    }
}

impl Browser {

    pub async fn png(&mut self) -> Result<Vec<u8>, String> {
        let value = self
            .call(
                "Page.captureScreenshot",
                json!({"format":"png","fromSurface":true,"captureBeyondViewport":false}),
            )
            .await?;
        STANDARD
            .decode(value["data"].as_str().ok_or("渲染器未返回图像")?)
            .map_err(|e| e.to_string())
    }
    pub async fn jpeg(&mut self) -> Result<Vec<u8>, String> {
        let value=self.call("Page.captureScreenshot",json!({"format":"jpeg","quality":85,"fromSurface":true,"captureBeyondViewport":false})).await?;
        STANDARD
            .decode(value["data"].as_str().ok_or("渲染器未返回图像")?)
            .map_err(|e| e.to_string())
    }

    pub async fn transparent_png(&mut self) -> Result<Vec<u8>, String> {
        self.call(
            "Emulation.setDefaultBackgroundColorOverride",
            json!({"color":{"r":0,"g":0,"b":0,"a":0}}),
        )
        .await?;
        let result = self.png().await;
        self.call("Emulation.setDefaultBackgroundColorOverride", json!({}))
            .await?;
        result
    }

    pub async fn close(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        let _ = self.profile.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_linux_host_keeps_sandbox_by_default() {
        let profile = tempfile::tempdir().unwrap();
        let args = launch_args(
            profile.path(),
            LaunchEnv {
                is_linux: false,
                in_container: false,
                is_root: false,
                no_sandbox_env: None,
            },
        );
        assert!(!args.iter().any(|a| a == "--no-sandbox"));
        assert!(!args.iter().any(|a| a == "--disable-dev-shm-usage"));
        assert!(
            args.contains(&format!("--user-data-dir={}", profile.path().display())),
            "missing user-data-dir in {args:?}"
        );
        assert_eq!(args.last().map(String::as_str), Some("about:blank"));
    }

    #[test]
    fn linux_bare_metal_nonroot_passes_dev_shm_but_keeps_sandbox() {
        let profile = tempfile::tempdir().unwrap();
        for falsy in [None, Some(""), Some("0"), Some("false"), Some("FALSE"), Some("off")] {
            let args = launch_args(
                profile.path(),
                LaunchEnv {
                    is_linux: true,
                    in_container: false,
                    is_root: false,
                    no_sandbox_env: falsy,
                },
            );
            assert!(
                args.iter().any(|a| a == "--disable-dev-shm-usage"),
                "expected --disable-dev-shm-usage on Linux for env={falsy:?}"
            );
            assert!(
                !args.iter().any(|a| a == "--no-sandbox"),
                "unexpected --no-sandbox on bare-metal nonroot Linux for env={falsy:?}"
            );
        }
    }

    #[test]
    fn linux_container_or_root_enables_no_sandbox_before_target_url() {
        let profile = tempfile::tempdir().unwrap();
        for (in_container, is_root) in [(true, false), (false, true), (true, true)] {
            let args = launch_args(
                profile.path(),
                LaunchEnv {
                    is_linux: true,
                    in_container,
                    is_root,
                    no_sandbox_env: None,
                },
            );
            let shm_idx = args
                .iter()
                .position(|a| a == "--disable-dev-shm-usage")
                .expect("missing --disable-dev-shm-usage");
            let sandbox_idx = args
                .iter()
                .position(|a| a == "--no-sandbox")
                .expect("missing --no-sandbox");
            let blank_idx = args
                .iter()
                .position(|a| a == "about:blank")
                .expect("missing about:blank");
            assert!(shm_idx < blank_idx);
            assert!(sandbox_idx < blank_idx);
            assert_eq!(
                args.iter().filter(|a| a.as_str() == "--no-sandbox").count(),
                1
            );
        }

        // Container/root flags alone do not disable sandbox on non-Linux platforms.
        let non_linux = launch_args(
            profile.path(),
            LaunchEnv {
                is_linux: false,
                in_container: true,
                is_root: true,
                no_sandbox_env: None,
            },
        );
        assert!(!non_linux.iter().any(|a| a == "--no-sandbox"));
    }

    #[test]
    fn no_sandbox_env_override_applies_across_hosts() {
        let profile = tempfile::tempdir().unwrap();
        for is_linux in [false, true] {
            for truthy in ["1", "true", "TRUE", " true ", "yes", "on"] {
                let args = launch_args(
                    profile.path(),
                    LaunchEnv {
                        is_linux,
                        in_container: is_linux,
                        is_root: is_linux,
                        no_sandbox_env: Some(truthy),
                    },
                );
                assert_eq!(
                    args.iter().filter(|a| a.as_str() == "--no-sandbox").count(),
                    1,
                    "expected single --no-sandbox for is_linux={is_linux}, env={truthy:?}"
                );
            }
        }
    }

    #[test]
    fn container_marker_detection_handles_docker_and_oci_markers() {
        let dir = tempfile::tempdir().unwrap();
        let dockerenv = dir.path().join(".dockerenv");
        let containerenv = dir.path().join(".containerenv");
        assert!(!in_linux_container_at(&dockerenv, &containerenv));

        std::fs::write(&dockerenv, b"").unwrap();
        assert!(in_linux_container_at(&dockerenv, &containerenv));

        std::fs::remove_file(&dockerenv).unwrap();
        std::fs::write(&containerenv, b"").unwrap();
        assert!(in_linux_container_at(&dockerenv, &containerenv));
    }
}
