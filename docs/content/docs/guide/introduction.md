+++
title = "Introduction"
description = "biliup 安装、Docker 部署、配置与使用指南"
date = 2021-05-01T08:00:00+00:00
updated = 2026-12-16T00:00:00+00:00
draft = false
weight = 10
sort_by = "weight"
template = "docs/page.html"

[extra]
lead = ' <a href="https://github.com/biliup/biliup">biliup</a>是一套集直播录制、弹幕保存、工作台剪辑压制与自动化 B 站投稿于一体的工具集，支持多 P 投稿、线路选择、并发控制、多机 Fleet 协同与边录边传。'
toc = true
top = false
+++

## 详细安装教程:
* [快速上手视频教程](https://www.bilibili.com/video/BV1jB4y1p7TK/) by [@milk](https://github.com/by123456by)
* [Ubuntu](https://blog.waitsaber.org/archives/129) 、[CentOS](https://blog.waitsaber.org/archives/163)
、[Windows](https://blog.waitsaber.org/archives/169) 教程 by [@waitsaber](https://github.com/waitsaber)
* [常见问题解决方案](https://blog.waitsaber.org/archives/167) by [@waitsaber](https://github.com/waitsaber)


## INSTALLATION

当前 `biliup` 为原生 Rust 构建（内嵌 WebUI 及 `mesio`、`stream-gears` 下载引擎），运行录制服务和命令行**无需安装 Python**。

> - PyPI 上的 `pip install biliup` 仅提供 `stream_gears` Python 编程接口绑定，**不包含** `biliup` 命令行入口或 Web 录制服务。
> - 当前 Rust 版斗鱼插件内置网页播放签名，无需额外安装 JavaScript 解释器。部分房间的原画需配置网页版 Cookie；HEVC 录制请使用 mesio、stream-gears 或兼容的新版 FFmpeg。详见 [斗鱼 Cookie 与画质设置](@/docs/tutorials/douyu-cookie-guide.md)。

1. 安装 __biliup__：
   - **Windows 桌面版**：从 [GitHub Releases](https://github.com/biliup/biliup/releases/latest) 下载 `biliup_*_x64-setup.exe`（或 `.msi`）安装即可，内置 FFmpeg，无需额外依赖。
   - **原生命令行（Linux / macOS / Windows）**：从 [GitHub Releases](https://github.com/biliup/biliup/releases/latest) 下载对应平台的 `biliupR-*` 压缩包，解压后将可执行文件 `biliup` 与同目录的 `render-tools/`（随包中文字体与 Emoji 字体）一并保留在安装目录并加入 `PATH`。
   - **npm（跨平台）**：直接运行 `npx @biliup/cli server --auth`，或全局安装 `npm i -g @biliup/cli` 后运行 `biliup server --auth`。
2. （可选）创建配置文件 **[config.toml](https://github.com/biliup/biliup/tree/master/public/config.toml)**（也可启动后直接在 WebUI 中配置并持久化至 `data/data.sqlite3`）：
    ```toml
    [streamers."1xx直播录像"] # 替换 1xx直播录像 为主播名
    url = ["https://www.twitch.tv/1xx"]
    tags = ["biliup"]

    [streamers."2xx直播录像"] # 注意不能与其他主播名重复
    url = ["https://www.twitch.tv/2xx"]
    tags = ["biliup"]
    ```
3. 启动与使用 __biliup__：
```shell
# 启动 Web 服务（默认仅监听本机 127.0.0.1:19159）
$ biliup server --auth
# 需要从局域网或远程访问时，显式绑定 0.0.0.0（非回环地址必须同时开启 --auth）
$ biliup server --bind 0.0.0.0 --auth
# 指定配置文件启动服务
$ biliup server --auth --config ./config.toml
# 命令行登录 B 站并生成 cookies.json
$ biliup login
# 查看版本与命令帮助
$ biliup --version
$ biliup --help
$ biliup server --help
```
配置文件同时支持 TOML 与 YAML 格式，完整示例详见 [config.toml](https://github.com/biliup/biliup/tree/master/public/config.toml) 与 [config.yaml](https://github.com/biliup/biliup/tree/master/public/config.yaml)。
__FFmpeg__ 在使用 `ffmpeg` 下载器、画面遮挡、弹幕压制或精确剪辑时作为依赖；YouTube、niconico 等平台及通用适配器依赖 `yt-dlp` 或 `streamlink`（Docker 镜像均已内置）。如果还有问题可以 [加群讨论](https://github.com/biliup/biliup/discussions/58#discussioncomment-2388776)。

> 使用上传功能需要登录 B 站：可在 WebUI「投稿管理 → 新增账号」中直接扫码登录（凭据保存在 `data/<mid>.json`），或在命令行执行 `biliup login` 获取 `cookies.json`。请定期备份工作目录下的 `data/`（含 `data/data.sqlite3`）。

> 首次使用 `--auth` 打开 WebUI 时，页面会引导初始化管理员密码（默认管理员用户名为 `biliup`）。若通过 HTTPS 反向代理访问，请附加 `--secure-session-cookie`；直接通过 HTTP 访问时不要开启该参数。

> 原生 `biliup server` 在前台运行，Linux 服务器推荐使用下方 `systemd` 或 Docker 托管后台运行并自动重启。


## Docker使用 🔨
### 方式一 使用 Docker Compose 或拉取官方镜像
 > 请注意替换 `/host/path` 为宿主机数据与录像保存目录。镜像 `ENTRYPOINT` 为 `biliup`，默认命令已内置 `server --bind 0.0.0.0 --auth`，**不支持**旧版 `--password` 命令行参数；首次启动后请立即访问 `http://<服务器IP>:19159` 设置管理员密码（用户名固定为 `biliup`）。

* 使用仓库自带的 `docker-compose.yml` 启动（默认将当前目录 `./data` 挂载到 `/opt`）：
```bash
docker compose up -d
```
* 使用 `docker run` 直接启动：
```bash
docker run -d --name biliup \
  --restart unless-stopped \
  -p 19159:19159 \
  -v /host/path:/opt \
  ghcr.io/biliup/caution:latest
```
* 使用自定义配置文件启动（覆盖命令时必须保留 `--bind 0.0.0.0 --auth`，否则宿主机端口映射无法访问容器内服务）：
```bash
# 在挂载目录准备配置文件 /host/path/config.toml
docker run -d --name biliup \
  --restart unless-stopped \
  -p 19159:19159 \
  -v /host/path:/opt \
  ghcr.io/biliup/caution:latest \
  server --bind 0.0.0.0 --auth --config /opt/config.toml
```
### 方式二 手动构建镜像
```bash
cd biliup
docker build -t biliup .
docker run -d --name biliup -p 19159:19159 -v /host/path:/opt biliup
```
### 进入容器 📦
1. 查看运行中的容器：
```bash
docker ps
```
2. 进入容器终端：
```bash
docker exec -it biliup /bin/bash
```


## 从源码运行biliup
* 克隆仓库：`git clone https://github.com/biliup/biliup.git && cd biliup`
* 构建前端静态产物（需 Node.js ≥ 20.9，`biliup-cli` 编译时通过 `rust-embed` 内嵌 `out/`）：
  ```shell
  $ npm ci
  $ npm run build
  ```
* 编译并运行原生 CLI / 服务端（需 Rust ≥ 1.95）：
  ```shell
  $ cargo build --locked --release -p biliup-cli --bin biliup
  $ ./target/release/biliup server --auth
  ```
* 前端独立热更新调试：`npm run dev`（访问 `http://localhost:3000`）
* （可选）本地开发安装 Python API 绑定：`maturin develop -m crates/stream-gears/Cargo.toml`


## yaml配置文件示例
可选项见[完整配置文件](https://github.com/biliup/biliup/tree/master/public/config.yaml),
tid投稿分区见[Wiki](https://github.com/biliup/biliup/wiki)；可选 `tid_v2` 指定新版分区 ID（与旧版 `tid` 可同时设置）
```yaml
streamers:
    xxx直播录像:
        url:
            - https://www.twitch.tv/xxx
        tags:
            - biliup
```


## EMBEDDING BILIUP
如果只需要在 Python 脚本中嵌入上传、登录或直链录制能力，可通过 `pip install biliup` 安装 `stream_gears` 原生扩展包：
### 上传
可直接使用 `stream_gears.upload`，或使用兼容封装 `biliup.plugins.bili_webup`：
```python
from biliup.plugins.bili_webup import BiliBili, Data

video = Data()
video.title = '视频标题'
video.desc = '视频简介'
video.source = '添加转载地址说明'
# 设置视频分区,默认为122 野生技能协会
video.tid = 171
# video.tid_v2 = 2102  # 可选：新版分区 ID
video.set_tag(['星际争霸2', '电子竞技'])
video.dynamic = '动态内容'
lines = 'AUTO'
tasks = 3
dtime = 14400 # 延后时间，单位秒（4小时~15天）
with BiliBili(video) as bili:
    bili.login("bili.cookie", {
        'cookies':{
            'SESSDATA': 'your SESSDATA',
            'bili_jct': 'your bili_jct',
            'DedeUserID__ckMd5': 'your ckMd5',
            'DedeUserID': 'your DedeUserID'
        },'access_token': 'your access_key'})
    for file in file_list:
        video_part = bili.upload_file(file, lines=lines, tasks=tasks)  # 上传视频，默认线路AUTO自动选择，线程数量3。
        video.append(video_part)  # 添加已经上传的视频
    video.delay_time(dtime) # 设置延后发布
    video.cover = bili.cover_up('/cover_path').replace('http:', '')
    ret = bili.submit()  # 提交视频
```
### 下载
```python
import stream_gears

segment = stream_gears.PySegment()
segment.time = 600  # 按 600 秒分段

stream_gears.download(
    url="https://example.com/live.flv",
    header_map={"user-agent": "Mozilla/5.0"},
    file_name="recording_%Y-%m-%dT%H_%M_%S",
    segment=segment,
    proxy=None,
)
```


## 使用建议
### 1. VPS上传线路选择
国内VPS网络费用较高，建议使用国外VPS，根据机器的硬盘等资源设置合理并发量。

b站上传目前有两种模式，分别为bup和bupfetch模式。
> bup：国内常用模式，视频直接上传到b站投稿系统。
>
> bupfetch：目前见于国外网络环境，视频首先上传至第三方文件系统，上传结束后通知bilibili投稿系统，再由b站投稿系统从第三方系统拉取视频，以保证某些地区用户的上传体验。

bup模式支持的上传方式为upos，其线路有：
* ws（网宿）
* qn（七牛）
* bda2（百度）

bupfetch模式支持的上传方式及线路有：
* ~~kodo（七牛）已失效~~
* ~~gcs (谷歌）已失效~~
* ~~bos (百度）已失效~~

国内基本选择upos模式的bda2线路，国外多为upos模式的ws和qn线路。bilibili采用客户端和服务器端线路探测相结合的方式，服务器会返回可选线路，客户端上传前会先发包测试选择一条延迟最低的线路，保证各个地区的上传质量。

### 2. 登录方案
推荐使用 WebUI「投稿管理 → 新增账号」扫码登录或命令行 `biliup login`（支持扫码登录、短信登录、浏览器登录及网页 Cookie 登录），登录凭据保存在 `data/<mid>.json` 或 `cookies.json` 中并支持自动续期与 `biliup renew` 刷新。

### 3. 推荐biliup配置
合理控制下载与上传并发数，并结合「空间配置」中的 `retention_hours`（投稿后保留时长）与 `min_free_space`（最小剩余磁盘水位）避免磁盘占满。

### 4. 关于录制的XML弹幕文件如何使用
使用方法有很多种：
- 直接在 biliup Web「剪辑台 → 直播场次 → 回看」中预览弹幕，或将遮挡图层与弹幕一次压制导出为 MP4，详见[录后弹幕合成](@/docs/tutorials/post-recording-render.md)
- 使用 [DanmakuFactory](https://github.com/hihkm/DanmakuFactory) 将XML弹幕文件转化为ASS字幕文件，然后使用一般播放器外挂加载字幕
- [AList](https://alist.nn.ci/zh/) 检测到同文件夹下的XML文件会自动挂载弹幕，实现带弹幕的录播效果
- 使用 [弹弹play](https://www.dandanplay.com/) 可直接挂载XML弹幕文件观看

### 5. 录制中断时的未完成录像
biliup **不会删除未完成的录像**。断流、CDN 切换、下载器出错、暂停或删除房间、退出程序时，已经写下的内容都会保留：
- FLV / TS（stream-gears、mesio、ffmpeg 录 FLV / TS 时）：截断后前面的内容仍可播放，照常作为一个分段保存，并照常进入上传和后处理（stream-gears 遇到读到一半断开的最后一个 tag 时只丢弃这一个 tag）。
- HLS fMP4（stream-gears、mesio 录 fMP4 时）：整片收齐了才写进文件，截断在分片中间的最后一小段直接丢掉（半个分片会让整个文件的结尾解不出来）；init segment 加完整分片拼起来照常可播。
- ffmpeg 录 MP4（`format: mp4`）：MP4 的索引（moov）在录制结束时才写，被中止的 MP4 无法播放，因此**不进入上传流程**；但文件不会被删除，会以 `.mp4.part` 的名字留在录像目录里，可以用 untrunc 等工具尝试修复，或自行删除。

### 6. 录制分段、画面遮挡和本地合并

录制分段时长可以使用预设或自定义值；启用画面遮挡时，可以在当前直播截帧上圈选区域，分段关闭后自动处理。程序默认不会将多个本地分段拼成单个文件；处理完成后可使用 FFmpeg `-c copy` 快速合并，也可自行配置后处理脚本。

入口、截图说明、碎片过滤与无重编码合并步骤见[录制分段、画面遮挡与本地合并](@/docs/tutorials/recording-and-masking.md)。斗鱼账号和自动续期见[斗鱼登录、Cookie 续期与画质设置](@/docs/tutorials/douyu-cookie-guide.md)。

### 7. 斗鱼录制中的 `Non-monotonous DTS` 日志
斗鱼 CDN 切换节点或主播推流重连时，FLV 流里的时间戳常会归 0（日志形如 `Non-monotonous DTS ... previous: 4877, current: 0`），切换瞬间还可能夹着空的 tag、重发的 onMetaData / 序列头，甚至重发整个 FLV 文件头。stream-gears 会按音频、视频轨道分别把后续时间戳平移接上，跳过残缺的 tag，录制继续进行；连接在 tag 中间断开时按正常断流结束，已录内容全部保留。这条日志只是提示，不需要处理。


## 平台扩展与处理钩子
内置直播平台解析器均以 Rust 实现在 `crates/biliup/src/downloader/live/` 下；未匹配内置规则的 `http(s)` 地址会自动回退到通用适配器（调用本机的 `yt-dlp` 或 `streamlink`）。

如需在录制流程中接入自定义转封装、压制、脚本或通知回调，可在 WebUI 直播间配置或配置文件中使用四阶段处理器钩子：
- `preprocessor`（下载前处理）：开始下载前执行 `run` 命令；
- `segment_processor`（分段时后处理）：每个分段关闭后依次执行 `run`、`remux`、`render`；
- `downloaded_processor`（下载后处理）：整场下载及分段处理完成后执行一次 `run`，普通录制会等待其完成（可通过 `BILIUP_OUTPUT` 返回替换文件列表）后再上传；
- `postprocessor`（后处理）：上传投稿完成后执行 `webhook`、`run`、`mv`、`rm`。

各阶段的输入输出协议与示例见[录后弹幕合成](@/docs/tutorials/post-recording-render.md)与[录制分段、画面遮挡与本地合并](@/docs/tutorials/recording-and-masking.md)。

## LINUX下配置开机自启
开机自启可参照以下模板创建systemd unit:
1. 创建service文件：
```shell
$ nano ~/.config/systemd/user/biliupd.service
```
2. service文件的内容
```
[Unit]
Description=Biliup Startup
Documentation="https://biliup.github.io/biliup"
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
WorkingDirectory=[在此填入你的config所在目录]
ExecStart=/usr/bin/biliup server --auth

[Install]
WantedBy=default.target
```
3. 启用service并启动：
```shell
$ systemctl --user enable biliupd
$ systemctl --user start biliupd
```


## Deprecated
* ~~selenium操作浏览器上传两种方式(详见bili_chromeup.py)~~
* ~~Windows图形界面版在release中下载AutoTool.msi进行安装~~[~~AutoTool.msi~~](https://github.com/ForgQi/bilibiliupload/releases/tag/v0.1.0)
* 相关配置示例在[config.yaml](https://github.com/biliup/biliup/tree/master/public/config.yaml)、[config.toml](https://github.com/biliup/biliup/tree/master/public/config.toml)文件中，如直播间地址、投稿模板参数等
* 由于账号密码登录大概率触发风控验证，推荐使用 WebUI 扫码登录或命令行 `biliup login` 登录
* 旧版 Python `pip install biliup` 守护进程命令（`biliup start` / `stop` / `restart`）及 Python 插件目录 `engine/plugins/` 已被原生 Rust `biliup server` 取代

> 关于B站为什么不能多p上传\
目前bilibili网页端是根据用户权重来限制分p数量的，权重不够的用户切换到客户端的提交接口即可解除这一限制。
> 用户等级大于3，且粉丝数>1000，web端投稿不限制分p数量
