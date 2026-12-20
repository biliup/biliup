# biliup WebUI 统一设计规范（Apple HIG × Apple Web）

> **适用范围**：`biliup` 全量 WebUI 与 Tauri v2 桌面端（技术栈：`Next.js 16` + `React 19` + `@douyinfe/semi-ui v2.103` + `CSS / SCSS Modules` + 浏览器 NLE 剪辑工作台）。  
> **参考依据**：
> - [Apple Human Interface Guidelines](https://developer.apple.com/design/human-interface-guidelines)（通过 [`dickwu/apple-design-skill`](https://github.com/dickwu/apple-design-skill) 本地 HIG 规则集逐条核验，正文均以 `文件名.md › 章节名` 标注出处）；
> - Apple 网页产品视觉语言（`apple.com` 的中性层次与编辑级排版、`icloud.com` 的高明度浅灰画布与纯白卡片秩序、`developer.apple.com` 的技术文档信息密度与清晰交互）。
> - 凡超出 Apple HIG 原文、结合 Apple 网页美学与 `biliup` 工程实践作出的具体数值或选型，均以 **〔工程/视觉判断〕** 显式标出。
>
> **定位**：本文档是 `biliup` 前端视觉、交互、文案、无障碍与代码评审的**单一真源（Single Source of Truth）**。它延续并扩展既有的容器契约 [`app/ui/shell/sizes.ts`](app/ui/shell/sizes.ts) 与 [`eslint.config.mjs`](eslint.config.mjs) 门禁，目标是终结当前主控制台、`/login`、`/replay`、`/workbench` 与 `/outputs` 之间割裂的 4 套视觉体系。

---

## 目录

1. [设计愿景与双外观域模型](#1-设计愿景与双外观域模型)
2. [设计 Token 与色彩体系](#2-设计-token-与色彩体系)
3. [材质、表面层次与 Liquid Glass 边界](#3-材质表面层次与-liquid-glass-边界)
4. [排版、字阶与数值排印](#4-排版字阶与数值排印)
5. [布局、导航与响应式规范](#5-布局导航与响应式规范)
6. [容器、浮层、表单与交互控件](#6-容器浮层表单与交互控件)
7. [图标体系规范](#7-图标体系规范)
8. [反馈、视图四态与动效规范](#8-反馈视图四态与动效规范)
9. [文案、官方术语表与双语 i18n 规范](#9-文案官方术语表与双语-i18n-规范)
10. [专业暗色画布（NLE 剪辑与回放）融合桥接](#10-专业暗色画布nle-剪辑与回放融合桥接)
11. [无障碍底线、工程门禁与分期收敛清单](#11-无障碍底线工程门禁与分期收敛清单)

---

## 1. 设计愿景与双外观域模型

### 1.1 产品定位与核心设计主张

`biliup` 同时服务两类高频场景：
1. **7×24 小时直播录传运维台**（控制台 `/`、`/streamers`、`/nodes`、`/sessions`、`/upload-manager`、`/outputs`、`/runtime`、`/settings`、`/login`）：用户需要一秒扫清「谁在录制、写盘是否正常、哪台节点异常、投稿是否卡住」，视觉必须**安静、克制、零噪音、高对比、数据稳固不抖动**。
2. **沉浸式媒体审看与浏览器 NLE 剪辑台**（`/workbench`、`/replay`、`VideoPlayer` 沉浸弹窗）：画面与波形是绝对主角，界面退居深灰中性背景之后，减少环境色对色彩与画面细节的干扰。

### 1.2 Apple 八大设计原则在 `biliup` 中的落地

依据 `design-principles.md`（Apple 2026 年 6 月更新的 8 项核心原则）与 Apple 网页美学，确立如下约束：

| Apple 原则（引用） | 在 `biliup` WebUI 中的硬性要求 |
| --- | --- |
| **Purpose（明确目的）** `design-principles.md › Purpose` | 每屏只突出 1 个核心任务；页头最多 1 个实心主按钮，避免 3–4 个同权重按钮平铺争抢视线。 |
| **Agency（用户掌控）** `design-principles.md › Agency` | 不可逆操作（删直播间/删录像/重启服务）必须清晰预警；表单离开/提交期保留上下文，禁止无故丢失用户输入；支持键盘直达与可撤销优先（`heritage.md › Forgiveness`）。 |
| **Responsibility（安全负责）** `design-principles.md › Responsibility` | Cookie、密钥、凭证类字段默认脱敏且明确提示风险；报错必须直述原因与下一步修复动作，不吐裸堆栈或无意义状态码。 |
| **Familiarity（熟悉一致）** `design-principles.md › Familiarity` | **同一概念全站只有一种颜色、一个图标、一个术语、一种交互位置**（彻底终结“录制中”在首页绿、节点页红、会话页绛红的分裂）。 |
| **Flexibility（弹性适配）** `design-principles.md › Flexibility` | 完整跟随系统浅/深色、高对比度、减少动态、减少透明、200% 缩放；窗口从 360px 窄屏到 2560px 宽屏平滑适配，不依赖设备型号硬判（`layout.md › Size classes`）。 |
| **Simplicity（简洁克制）** `design-principles.md › Simplicity` | 像 `apple.com` 与 `icloud.com` 一样以**留白、对齐与 1px 细线**建立层次，不用重阴影、花哨渐变和冗余外框；高阶配置用渐进披露（抽屉/折叠区/Tab）收纳（`layout.md › Visual hierarchy`）。 |
| **Craft（精致工艺）** `design-principles.md › Craft` | 杜绝半像素字号（`12.5px` / `13.5px` / `15.5px`）、非常规字重（`550` / `650` / `760`）、未定义 CSS 变量和拼接顺序错位；实时数值强制 `tabular-nums`。 |
| **Delight（克制愉悦）** `design-principles.md › Delight` | 愉悦来自**瞬时响应、平滑过渡与清爽留白**，而不是装饰性 emoji、跳动徽章或与业务无关的特效（`heritage.md › Aesthetic integrity`）。 |

### 1.3 双外观域规则（彻底解决 4 套体系分裂）

依据 `dark-mode.md › Best practices`（应用默认应当完整尊重系统浅/深色外观；仅在全屏/沉浸式媒体浏览或剪辑等少数以画面为核心的场景中，可采用恒定深色工作区）：

| 外观域 | 涵盖路由与视图 | 外观策略 | 强制约束 |
| --- | --- | --- | --- |
| **域 A：Console（主控制台域）** | `/`、`/streamers`、`/nodes`、`/sessions`、`/upload-manager`、`/outputs`、`/archives`、`/runtime`、`/settings`、`/changelog`、`/login`、项目库 `ProjectLibrary` | **严格跟随系统浅色 / 深色**（`auto` / `light` / `dark`，通过 `ThemeButton` 与 `html[theme-mode]` 统一驱动） | **严禁**任何子页面（如 `/outputs`）引入编辑器暗色 `workspace.module.css`；**严禁** `/login` 脱离主 Token 自成 Figma 孤岛。 |
| **域 B：Studio Canvas（沉浸媒体/剪辑域）** | `/workbench`（NLE 剪辑工作台）、`/replay`（沉浸式录播回放页）、`FormDialog` 的 `immersive` 媒体播放弹窗 | **恒定深色中性工作室画布**（`#0D0D0F` 基底，避免纯 `#000` 过硬与高饱和色污染画面）〔工程/视觉判断〕 | 1. 仅媒体画布区使用 Studio Canvas；顶部返回壳层或与侧栏衔接处必须有清晰边界与统一的移动端汉堡安全区；<br>2. `/replay` 若采用暗色画布，**必须完整绑定全套深色语义 Token（含图表坐标轴、Tooltip、按钮前景对比度 ≥ 4.5:1）**，严禁只覆盖 10 个变量；<br>3. `/outputs` 是控制台管理列表而非剪辑画布，**必须划归域 A**。 |

---

## 2. 设计 Token 与色彩体系

> **依据**：`color.md › Best practices`、`color.md › System colors`、`dark-mode.md › Dark Mode colors`、`accessibility.md › Color and contrast`、`cross-platform.md › Vocabulary`。

### 2.1 核心色彩铁律

1. **禁止硬编码业务色值**：所有组件样式只能消费 `--biliup-*` 语义 Token 或其映射的 `--semi-color-*` 变量；严禁在 `.tsx` / `.scss` / `.css` 中散写 `#1890ff`、`#52c41a`、`#ff4d4f`、`#74ddc6`、`#e9e6f0` 等魔数色值（`color.md › Specifications`："Avoid hard-coding system color values"）。
2. **禁止使用反转灰阶色板画阴影或遮罩**：Semi Design 在深色模式下会将 `--semi-grey-9` 从 `28,31,35` 反转为 `249,249,249`。**严禁**在 `box-shadow` 或 `overlay/scrim` 中使用 `rgba(var(--semi-grey-9), ...)`（此写法已在当前代码库 13 个文件制造出深色模式白色光晕与乳白遮罩）。阴影与遮罩一律使用固定黑色通道 Token `--biliup-shadow-*` 与 `--biliup-scrim`。
3. **单一品牌强调色，极度克制使用**（`color.md › App accent colors`、`liquid-glass.md › Color on glass`）：借鉴 Apple Web（`#0071E3` / `#2997FF`）的理性蓝，收敛全站 5 种漂移青蓝，仅保留 **1 组品牌主色**，只用于主按钮、导航当前态、输入焦点环与文本链接。
4. **全局声明 `color-scheme`**：必须在 `app/globals.css` 根据 `html[theme-mode]` 显式声明 `color-scheme: light` 与 `color-scheme: dark`，确保浏览器原生滚动条、表单控件、日期选择器与焦点轮廓自动同步暗色。

### 2.2 统一语义 Token 蓝图（Light / Dark / Studio Canvas）〔工程/视觉判断〕

在 `app/styles/tokens.css`（由 `app/globals.css` 首行导入）集中定义 `--biliup-*`，并同步覆写 Semi Design 顶层品牌与表面变量，让 Semi 组件与自定义 CSS Modules 天然同源：

```css
/* ===== 1. 浅色模式（Apple Web / iCloud 风格中性浅灰画布 + 纯白浮起面）===== */
html[theme-mode="light"],
body[theme-mode="light"] {
  color-scheme: light;

  /* 表面层级（遵循 dark-mode.md Base / Grouped / Elevated 对应关系） */
  --biliup-bg-canvas: #f5f5f7;        /* 页面底布（类似 apple.com / icloud.com 浅灰基底） */
  --biliup-bg-surface: #ffffff;       /* 一级卡片、表单面、独立内容区 */
  --biliup-bg-elevated: #ffffff;      /* 浮层：弹窗、抽屉、Popover、下拉菜单 */
  --biliup-bg-sidebar: #fbfbfd;       /* 侧边栏与吸顶页头底面 */
  --biliup-bg-subtle: #ebebf0;        /* 悬停淡灰、输入槽、次要标签底 */
  --biliup-bg-hover: rgba(0, 0, 0, 0.04);
  --biliup-bg-active: rgba(0, 0, 0, 0.08);

  /* 文字层级（均通过 WCAG AA，正文在 #FFFFFF 与 #F5F5F7 上均 > 14:1 / 5.7:1） */
  --biliup-text-primary: #1d1d1f;     /* 主标题与正文（contrast vs #fff = 16.9:1） */
  --biliup-text-secondary: #515154;   /* 次级说明与表头（contrast vs #f5f5f7 = 7.3:1） */
  --biliup-text-tertiary: #6e6e73;    /* 辅助注记、占位符、时间戳（contrast vs #fff = 5.0:1） */
  --biliup-text-disabled: #aeaeb2;    /* 禁用态文字 */

  /* 边框与分隔线（1px 极细发丝线） */
  --biliup-border-subtle: rgba(0, 0, 0, 0.08);
  --biliup-border-strong: rgba(0, 0, 0, 0.16);

  /* 品牌强调色（Apple Blue，按钮白字对比度 4.7:1 ≥ AA） */
  --biliup-accent: #0071e3;
  --biliup-accent-hover: #0077ed;
  --biliup-accent-active: #0064cc;
  --biliup-accent-soft: rgba(0, 113, 227, 0.10);
  --biliup-accent-fg: #ffffff;

  /* 语义状态色（前景色在纯白面均 ≥ 4.5:1，配合 10%–14% 淡底用于徽章） */
  --biliup-status-recording: #d70015; /* 录制中 LIVE（Apple Accessible Red，vs #fff = 5.5:1） */
  --biliup-status-recording-bg: rgba(215, 0, 21, 0.10);
  --biliup-status-ok: #1e7e34;        /* 在线 / 成功 / 已就绪（vs #fff = 5.1:1） */
  --biliup-status-ok-bg: rgba(30, 126, 52, 0.10);
  --biliup-status-warn: #9a5b00;      /* 警告 / 暂停 / 重试中（深琥珀字，vs #fff = 5.4:1，禁白字黄底！） */
  --biliup-status-warn-bg: rgba(180, 110, 0, 0.12);
  --biliup-status-danger: #c41d1d;    /* 错误 / 离线 / 破坏性操作（vs #fff = 5.9:1） */
  --biliup-status-danger-bg: rgba(196, 29, 29, 0.10);
  --biliup-status-info: #0066cc;      /* 排队 / 处理中 / 信息提示（vs #fff = 5.6:1） */
  --biliup-status-info-bg: rgba(0, 102, 204, 0.10);
  --biliup-status-idle: #6e6e73;      /* 监控空闲 / 未开播 / 已归档 */
  --biliup-status-idle-bg: rgba(110, 110, 115, 0.12);

  /* 阴影与遮罩（始终使用真实黑色通道，绝不用 --semi-grey-9） */
  --biliup-shadow-sm: 0 1px 2px rgba(0, 0, 0, 0.04), 0 2px 6px rgba(0, 0, 0, 0.04);
  --biliup-shadow-md: 0 4px 16px rgba(0, 0, 0, 0.08), 0 1px 3px rgba(0, 0, 0, 0.04);
  --biliup-shadow-lg: 0 12px 36px rgba(0, 0, 0, 0.14), 0 2px 8px rgba(0, 0, 0, 0.06);
  --biliup-scrim: rgba(0, 0, 0, 0.38);

  /* 毛玻璃功能层（仅用于吸顶 Header、壁纸态侧栏与浮动控制条） */
  --biliup-glass-regular-bg: rgba(251, 251, 253, 0.78);
  --biliup-glass-regular-border: rgba(0, 0, 0, 0.08);
  --biliup-glass-blur: blur(20px) saturate(180%);

  /* 同步映射至 Semi Design 核心变量 */
  --semi-color-primary: var(--biliup-accent);
  --semi-color-primary-hover: var(--biliup-accent-hover);
  --semi-color-primary-active: var(--biliup-accent-active);
  --semi-color-primary-light-default: var(--biliup-accent-soft);
  --semi-color-bg-0: var(--biliup-bg-canvas);
  --semi-color-bg-1: var(--biliup-bg-surface);
  --semi-color-bg-2: var(--biliup-bg-elevated);
  --semi-color-text-0: var(--biliup-text-primary);
  --semi-color-text-1: var(--biliup-text-secondary);
  --semi-color-text-2: var(--biliup-text-tertiary);
  --semi-color-border: var(--biliup-border-subtle);
}

/* ===== 2. 深色模式（Apple HIG Base vs Elevated 递增亮度层级，避免纯白刺眼）===== */
html[theme-mode="dark"],
body[theme-mode="dark"] {
  color-scheme: dark;

  --biliup-bg-canvas: #0f0f12;        /* Base 画布（柔和深炭黑，避免纯黑与卡片硬切） */
  --biliup-bg-surface: #1c1c1e;       /* 一级卡片面（Apple systemGray6 dark） */
  --biliup-bg-elevated: #2c2c2e;      /* 浮层：弹窗、抽屉、Popover（Apple elevated surface） */
  --biliup-bg-sidebar: #161618;       /* 侧边栏与吸顶页头 */
  --biliup-bg-subtle: #252528;        /* 悬停槽、输入槽 */
  --biliup-bg-hover: rgba(255, 255, 255, 0.06);
  --biliup-bg-active: rgba(255, 255, 255, 0.11);

  --biliup-text-primary: #f5f5f7;     /* 主文字（柔白，contrast vs #1c1c1e = 15.8:1） */
  --biliup-text-secondary: #b0b0b6;   /* 次级文字（contrast vs #1c1c1e = 8.1:1） */
  --biliup-text-tertiary: #8e8e93;    /* 辅助文字（contrast vs #1c1c1e = 5.3:1 ≥ AA） */
  --biliup-text-disabled: #5c5c61;

  --biliup-border-subtle: rgba(255, 255, 255, 0.10);
  --biliup-border-strong: rgba(255, 255, 255, 0.18);

  --biliup-accent: #2997ff;           /* Apple Dark Blue（文字链接对比度 vs #1c1c1e = 6.1:1） */
  --biliup-accent-hover: #47a6ff;
  --biliup-accent-active: #147ce5;
  --biliup-accent-soft: rgba(41, 151, 255, 0.16);
  --biliup-accent-fg: #ffffff;        /* 实心主按钮用 #0071e3 底 + #fff 字，保证 ≥ 4.7:1 */
  --biliup-accent-solid-bg: #0071e3;

  --biliup-status-recording: #ff453a; /* Apple Dark Red（vs #1c1c1e = 5.3:1） */
  --biliup-status-recording-bg: rgba(255, 69, 58, 0.16);
  --biliup-status-ok: #30d158;        /* Apple Dark Green（vs #1c1c1e = 8.7:1） */
  --biliup-status-ok-bg: rgba(48, 209, 88, 0.15);
  --biliup-status-warn: #ffd60a;      /* Apple Dark Yellow（配深色字或暗底浅字，vs #1c1c1e = 12.1:1） */
  --biliup-status-warn-bg: rgba(255, 214, 10, 0.15);
  --biliup-status-danger: #ff6961;    /* 错误 / 危险（vs #1c1c1e = 6.4:1） */
  --biliup-status-danger-bg: rgba(255, 69, 58, 0.16);
  --biliup-status-info: #64d2ff;      /* 处理中 / 队列（vs #1c1c1e = 10.2:1） */
  --biliup-status-info-bg: rgba(100, 210, 255, 0.15);
  --biliup-status-idle: #98989d;
  --biliup-status-idle-bg: rgba(152, 152, 157, 0.16);

  --biliup-shadow-sm: 0 1px 3px rgba(0, 0, 0, 0.36);
  --biliup-shadow-md: 0 8px 24px rgba(0, 0, 0, 0.48);
  --biliup-shadow-lg: 0 18px 48px rgba(0, 0, 0, 0.65);
  --biliup-scrim: rgba(0, 0, 0, 0.62);

  --biliup-glass-regular-bg: rgba(22, 22, 24, 0.78);
  --biliup-glass-regular-border: rgba(255, 255, 255, 0.10);

  --semi-color-primary: var(--biliup-accent);
  --semi-color-primary-hover: var(--biliup-accent-hover);
  --semi-color-primary-active: var(--biliup-accent-active);
  --semi-color-primary-light-default: var(--biliup-accent-soft);
  --semi-color-bg-0: var(--biliup-bg-canvas);
  --semi-color-bg-1: var(--biliup-bg-surface);
  --semi-color-bg-2: var(--biliup-bg-elevated);
  --semi-color-text-0: var(--biliup-text-primary);
  --semi-color-text-1: var(--biliup-text-secondary);
  --semi-color-text-2: var(--biliup-text-tertiary);
  --semi-color-border: var(--biliup-border-subtle);
}

/* ===== 3. 高对比度模式（accessibility.md › Color and contrast）===== */
@media (prefers-contrast: more) {
  html[theme-mode="light"] {
    --biliup-border-subtle: rgba(0, 0, 0, 0.28);
    --biliup-border-strong: rgba(0, 0, 0, 0.50);
    --biliup-text-secondary: #1d1d1f;
    --biliup-text-tertiary: #3a3a3c;
  }
  html[theme-mode="dark"] {
    --biliup-border-subtle: rgba(255, 255, 255, 0.30);
    --biliup-border-strong: rgba(255, 255, 255, 0.55);
    --biliup-text-secondary: #f5f5f7;
    --biliup-text-tertiary: #d1d1d6;
  }
}
```

### 2.3 「一色一义」全站状态色规范表

依据 `color.md › Best practices`（*"Avoid using the same color to mean different things"*）与 `accessibility.md › Color and contrast`（绝不单靠颜色传达状态，必须配图形符号或文字标签），全站 `/`、`/streamers`、`/nodes`、`FleetSummary`、`/sessions`、`/upload-manager`、`/outputs` 必须严格共用以下单一映射：

| 业务状态 | 唯一语义色 Token | 视觉双编码（形状 + 文案） | 禁止的反模式 |
| --- | --- | --- | --- |
| **录制中（LIVE）** | `--biliup-status-recording`（广播红 `#D70015` / `#FF453A`） | 实心红点（脉冲动画受 `prefers-reduced-motion` 控制）+「录制中」 | 禁止在首页用绿色、在节点页用红色、在会话页用绛红 |
| **节点在线 / 上传成功 / 健康** | `--biliup-status-ok`（系统绿 `#1E7E34` / `#30D158`） | 实心绿点或对勾图标 +「在线 / 已完成」 | 禁止与「录制中」混用同一绿色 |
| **监控空闲 / 等待开播 / 未激活** | `--biliup-status-idle`（中性灰 `#6E6E73` / `#98989D`） | 空心灰圆或灰点 +「监控中 / 待机」 | 禁止把空闲监控误标成醒目彩色 |
| **已暂停 / 降级 / 注意** | `--biliup-status-warn`（深琥珀 `#9A5B00` 浅 / `#FFD60A` 深）+ `*-bg` 淡底 | 暂停/三角警告图标 +「已暂停 / 告警」 | **禁止**白字铺亮黄底（修复 `status.tsx` 对比度失效） |
| **上传中 / 转码中 / 排队中** | `--biliup-status-info`（信息蓝 `#0066CC` / `#64D2FF`） | 进度环/加载图标 +「上传中 / 处理中」 | 禁止用紫色或随机青色表达进度 |
| **失败 / 节点离线 / 危险** | `--biliup-status-danger`（错误红 `#C41D1D` / `#FF6961`） | 叉号/感叹图标 +「失败 / 离线」 | 录制红点始终配「录制中」与实时时长/码率，错误红配叉号/感叹号图标区分 |
| **平台 / 格式等元信息标签** | 中性灰槽（`--biliup-bg-subtle` + `--biliup-text-secondary`） | 扁平胶囊文字标签（如 `B 站`、`FLV`） | 禁止在 `LiveView` 与 `LiveMonitor` 之间互相反转绿/灰配色 |

### 2.4 第三方与嵌入式组件暗色适配红线

- **二维码（`QRcode.tsx`）**：二维码本体在浅/深色模式下**必须**始终置于纯白静区（`background: #ffffff; padding: 12px; border-radius: 12px`）内，避免深色模式下无法扫码。
- **JSON / 代码树（`/runtime` `<JSONTree>`）**：严禁使用固定 Solarized Light 主题，必须绑定 `theme-mode` 同步切换深浅配色。
- **数据图表（`RateChart`、节点指标图）**：坐标轴线、刻度字色、网格线与 Tooltip 背景必须从 `--biliup-*` 读取，严禁写死黑字白底。
- **第三方流画布 / 节点编辑器（`ProcessingFlowEditor`）**：节点填充、连线与画布网格一律使用 `--biliup-bg-surface` / `--biliup-border-subtle`，清除硬编码 `#e9e6f0`。

---

## 3. 材质、表面层次与 Liquid Glass 边界

> **依据**：`materials.md › Liquid Glass`、`materials.md › Standard materials`、`liquid-glass.md › The two layers`、`liquid-glass.md › Review checklist`、`liquid-glass.md › Cross-platform translation`。

### 3.1 严格的两层材质纪律

Apple HIG 明确规定：**Liquid Glass（毛玻璃半透明材质）只属于浮动在内容之上的功能层（Functional Layer），严禁进入内容层（Content Layer）**（`liquid-glass.md › Where the material belongs`）。

```text
┌──────────────────────────────────────────────────────────┐
│ 功能层（Functional Layer）— 允许克制使用 Regular/Clear Glass │
│ 吸顶 PageHeader · 自定义壁纸态侧边栏 · 播放器/NLE 浮动控制条   │
├──────────────────────────────────────────────────────────┤
│ 内容层（Content Layer）— 严禁毛玻璃，仅用实底分层与 1px 细线   │
│ 卡片 · 表格 · 表单 · 列表行 · 日志面板 · 设置分组             │
└──────────────────────────────────────────────────────────┘
```

| 场景 | 允许的材质变体 | CSS / 桌面实现 |
| --- | --- | --- |
| **吸顶 `PageHeader`** | Regular Glass（滚动内容从其下方穿过时呈现柔和虚化） | `background: var(--biliup-glass-regular-bg); backdrop-filter: var(--biliup-glass-blur); -webkit-backdrop-filter: var(--biliup-glass-blur); border-bottom: 1px solid var(--biliup-glass-regular-border);` |
| **自定义背景（`body.app-has-bg`）下的侧栏与内容卡片** | 侧栏用 Regular Glass（`blur(24px) saturate(160%)`）；内容卡片**不用高透玻璃**，改用高不透明度实感表面（浅色 `rgba(255,255,255,0.88)` / 深色 `rgba(28,28,30,0.88)`）保证文字对比度 ≥ 7:1 | 解决目前 `body.app-has-bg` 透底导致文字与壁纸撞色的问题；所有内容块在壁纸模式下必须保持清晰可读 |
| **视频播放器 / `/replay` 浮动控制条** | Clear Glass（仅在富媒体画面上允许使用，`liquid-glass.md › Which variant`） | 暗色半透 `rgba(18, 18, 20, 0.52)` + `backdrop-filter: blur(14px) saturate(140%)`；若底层视频明亮，需叠加 `rgba(0, 0, 0, 0.35)` 底部渐变暗角（`materials.md › Liquid Glass`） |
| **Tauri v2 桌面端窗口** | 优先使用系统原生材质（macOS `NSVisualEffectView` / Windows Mica 或 Acrylic，`window-vibrancy`）而非全屏 CSS 伪玻璃（`liquid-glass.md › Tauri and Electron`） | 原生材质自动响应系统「降低透明度」；WebView 内 CSS 毛玻璃**必须**手工提供降级分支 |

### 3.2 必须实现的「降低透明度」降级规则

依据 `liquid-glass.md › Tauri and Electron` 与 `code-audit.md › Liquid Glass in code`：

```css
/* Chromium / Windows Tauri / 支持标准媒体查询的浏览器 */
@media (prefers-reduced-transparency: reduce), (prefers-contrast: more) {
  :root {
    --biliup-glass-regular-bg: var(--biliup-bg-sidebar);
    --biliup-glass-blur: none;
  }
}

/* macOS / Linux WebKit（Tauri WebView 不支持 prefers-reduced-transparency 时由壳层或用户设置写入） */
html[data-reduce-transparency="true"] {
  --biliup-glass-regular-bg: var(--biliup-bg-sidebar);
  --biliup-glass-blur: none;
}
```

### 3.3 统一卡片配方与 6 档圆角阶梯〔工程/视觉判断〕

终止当前 5 套卡片写法与 18/26 种圆角散落现象，全站**仅允许以下 1 套标准卡片 + 6 档圆角 Token**：

- **标准内容卡片（`.biliup-card`）**：
  - `background: var(--biliup-bg-surface);`
  - `border: 1px solid var(--biliup-border-subtle);`
  - `border-radius: var(--biliup-radius-lg);`（`12px`）
  - `box-shadow: var(--biliup-shadow-sm);`（浅色极轻托起，深色主要靠表面亮度差与 1px 边框区分，绝不叠厚阴影）
  - **禁止卡片套卡片**：详情页/表单页遵循 [`app/ui/shell/sizes.ts`](app/ui/shell/sizes.ts) 约定——不套单体大外框，用 `24px` 留白、分区标题与 `1px` 分隔线组织内容。
- **全站唯六圆角阶梯（`--biliup-radius-*`）**：

| Token | 数值 | 唯一适用对象 |
| --- | --- | --- |
| `--biliup-radius-xs` | `4px` | 键盘快捷键 `<kbd>`、进度条轨道、微缩略图、NLE 时间轴切片 |
| `--biliup-radius-sm` | `6px` | 小标签、迷你按钮、输入内嵌微控件、NLE 工具条控件 |
| `--biliup-radius-md` | `8px` | 常规按钮、输入框、侧边栏导航项、下拉菜单项、告警条 |
| `--biliup-radius-lg` | `12px` | 标准卡片、表格外容器、视频封面图、列表分组盒 |
| `--biliup-radius-xl` | `16px` | 居中弹窗（`FormDialog`）、登录卡片、欢迎引导卡 |
| `--biliup-radius-pill` | `999px` | 状态圆点、胶囊徽章、头像、分段开关滑块 |

---

## 4. 排版、字阶与数值排印

> **依据**：`typography.md › Best practices`、`typography.md › Supporting Dynamic Type`、`cross-platform.md › Vocabulary`。

### 4.1 统一字体栈（终结 7 套字体混用与 `/login` 裸写 `"PingFang SC"`）

```css
:root {
  --biliup-font-sans: -apple-system, BlinkMacSystemFont, "SF Pro Text", "SF Pro Display",
    "PingFang SC", "Hiragino Sans GB", "Segoe UI", "Microsoft YaHei", system-ui, sans-serif;
  --biliup-font-mono: "SF Mono", ui-monospace, Menlo, Monaco, Consolas,
    "Liberation Mono", "Courier New", monospace;
}
```

- **铁律**：
  1. 全站只允许使用 `--biliup-font-sans` 与 `--biliup-font-mono` 两组字体栈（`typography.md › Best practices`："Minimize the number of typefaces"）；**彻底移除**未加载的 `DM Sans`、无回退的 `"PingFang SC"` 与手写 `Arial`/`Helvetica`。
  2. **仅允许 4 档标准字重**：`400`（正文）、`500`（交互控件/导航/标签）、`600`（标题/强调/数值主角）、`700`（品牌/超大展示数字）。**禁止** `300`/`200`（`typography.md`："Avoid light font weights"）以及非常规插值 `550`/`650`/`760`。
  3. **禁止半像素字号**：全站清除 `12.5px`、`13.5px`、`15.5px` 等小数像素，全部对齐整数 px 或 `rem`。

### 4.2 统一字阶表（Apple Web 光学字距 × macOS 桌面密度）〔工程/视觉判断〕

结合 `typography.md › Platform considerations`（macOS 默认正文 13pt、底线 10pt；iOS 正文 17pt、底线 11pt）与中文屏幕渲染可读性，规定如下字阶：

| 角色 Token | 字号 | 字重 | 行高 | 字距 (`letter-spacing`) | 典型用法 |
| --- | --- | --- | --- | --- | --- |
| `--biliup-type-display` | `28px` | `600` | `1.20` | `-0.02em` | `/login` 主标题、空态/引导页展示标题、核心总览大数字 |
| `--biliup-type-page-title` | `20px` | `600` | `1.30` | `-0.015em` | 统一 `<PageHeader>` 页面主标题（对齐 Semi `Title heading={4}`） |
| `--biliup-type-section` | `16px` | `600` | `1.35` | `-0.01em` | 分区标题、抽屉/弹窗标题（`.sheetTitle`） |
| `--biliup-type-card-title` | `15px` | `600` | `1.40` | `-0.005em` | 卡片主标题、直播间名称、节点名称 |
| `--biliup-type-body` | `14px` | `400` | `1.50` | `0` | 控制台正文、表单输入值、表格单元格、弹窗说明 |
| `--biliup-type-ui` | `13px` | `500` | `1.40` | `0` | 侧边栏导航项、按钮、Tab 标签、NLE 面板常规项 |
| `--biliup-type-caption` | `12px` | `400` | `1.45` | `0` | 表单 `extraText` 统一字号、次级元数据、时间戳、表头（`500`） |
| `--biliup-type-micro` | `11px` | `500` | `1.30` | `+0.03em` | 仅限侧栏分组眉标（`groupTitle`）、版本号、`<kbd>` 与 NLE 刻度（**桌面绝对下限，禁止低于 11px**） |

> **移动端可读性底线**：Compact 视口（`<= 640px`）下，所有表单 `<input>`/`<select>`/`<textarea>` 字号 **≥ `16px`**（防止 iOS Safari 聚焦自动放大页面），正文不低于 `14px`。

### 4.3 强制等宽数字（`tabular-nums`）清单

凡随时间刷新、按列对齐或表示度量的数字，**必须**附加 `font-variant-numeric: tabular-nums`（需要严格逐字符对齐时叠加 `--biliup-font-mono`）：
- 实时写盘速率（`MB/s`）、网络码率（`kbps`）、CPU/内存/磁盘占用率；
- 录制时长、视频播放进度、NLE 时间码（`00:12:34.12`）；
- 文件大小、分 P 序号、队列计数、分页页码、日志时间戳、版本号。

---

## 5. 布局、导航与响应式规范

> **依据**：`layout.md › Visual hierarchy`、`layout.md › Adaptability`、`layout.md › Size classes`、`layout.md › Guides and safe areas`、`sidebars.md › Best practices`、`designing-for-macos.md › Best practices`。

### 5.1 4px 间距栅格与统一内容容器〔工程/视觉判断〕

- **间距基元**：全站间距严格取 `4px` 倍数：`4 / 8 / 12 / 16 / 20 / 24 / 32 / 48px`。
- **内容容器两档收敛**（取代现存 6 种互不相容的宽度与边距）：
  1. **标准内容页（`FormPage` / 列表 / 配置页）**：`max-width: 1280px; margin: 0 auto; padding: 24px 28px 48px;`（Compact 下自动收敛为 `16px 16px 36px`）。
  2. **流式画布页（`/workbench`、`/replay`、全宽实时日志/拓扑画布）**：`width: 100%; max-width: none; padding: 0;`（内部面板各自滚动，页面根容器 `overflow: clip`）。
- **单滚动容器与单 `<main>` 铁律**：`app/(app)/layout.tsx` 提供的 `.main` 是控制台唯一主 `<main>` 与滚动容器；任何子页面**严禁**再嵌套 `<main>` 标签（修复 `/outputs`、`/workbench`、`ProjectLibrary` 嵌套 `<main>` 问题）。

### 5.2 3 档语义断点（终结 14 个零散断点）〔工程/视觉判断〕

依据 `layout.md › Size classes`（按可用空间而非设备型号做布局决策），将全站所有 `@media` 断点收敛为 **3 档**（与 [`app/ui/shell/sizes.ts`](app/ui/shell/sizes.ts) 的 `NARROW = 640` 完全对齐）：

| 断点名 | 视口条件 | 布局行为 |
| --- | --- | --- |
| **Compact（窄屏/手机）** | `max-width: 640px` | 侧边栏变为滑出抽屉，左上角显示 `.burger`（`40×40px` 或含 `44×44px` 点击热区）；所有页面顶栏统一左留 `60px` 安全区；`FormSheet` 占满 100% 宽度，`lg` 档 `FormDialog` 全屏；表单标签切为顶部堆叠。 |
| **Medium（平板/半屏分栏）** | `641px ~ 960px` | 侧边栏默认可折叠为 `60px` 图标栏；多列统计卡由 4 列降为 2 列；页内双栏配置折为单栏或可折叠检查器。 |
| **Regular（桌面宽屏）** | `min-width: 961px` | 侧边栏默认 `220px` 展开；完整展示多列卡片、数据表格与右侧抽屉上下文；充分利用大屏减少不必要模态跳转（`designing-for-macos.md › Best practices`）。 |

> 组件内部自适配（例如统计卡片在窄侧栏与宽主区复用）优先使用 CSS `@container` 容器查询，不再新增任意像素值的 `@media`。

### 5.3 Regular 与 Compact 布局骨架线框图

```text
Regular (> 960px)                                 Compact (<= 640px)
┌──────────┬─────────────────────────────────┐    ┌──────────────────────────┐
│ Brand    │ Sticky PageHeader (Glass, 64px) │    │ [☰] Page Title   [+ 主动作]│
│ ──────── │ [Icon] Page Title    [次] [+主] │    ├──────────────────────────┤
│ 录播     ├─────────────────────────────────┤    │ 筛选 / Tabs（单行可横滑）   │
│  概览    │                                 │    ├──────────────────────────┤
│  直播间  │  Content (max-width: 1280px)    │    │                          │
│  录制会话│  ┌────────┐ ┌────────┐ ┌──────┐ │    │  ┌────────────────────┐  │
│  节点    │  │ Card 1 │ │ Card 2 │ │Card 3│ │    │  │ Card 1 (100% 宽)   │  │
│ 创作投稿 │  └────────┘ └────────┘ └──────┘ │    │  └────────────────────┘  │
│  工作台  │  ─────────────────────────────  │    │  ┌────────────────────┐  │
│  成品    │  Section Title                  │    │  │ Card 2 (100% 宽)   │  │
│  投稿模板│  Clean list / table (1px rules) │    │  └────────────────────┘  │
│ ──────── │                                 │    │                          │
│ ● 在线   │                                 │    │  (点击 ☰ 滑出 240px 侧栏) │
│ [☀] [⇄] │                                 │    │                          │
└──────────┴─────────────────────────────────┘    └──────────────────────────┘
```

### 5.4 页头、侧边栏与子导航统一规定

1. **全站统一 `<PageHeader>`**：
   - 所有控制台路由（含 `/outputs`、`/nodes`、`/runtime`、`/settings`、`/archives`）统一使用 `app/(app)/components/PageHeader.tsx`，禁止页面自造 5 种不同高度与字号的顶部条；
   - 移动端（`<= 640px`）任何可见顶栏（包括 `/workbench` 与 `/replay` 在壳层内的顶栏）**必须**保留 `padding-left: 60px`（`safe-area` 避让固定 `.burger`），严禁汉堡按钮盖住标题、Logo 或返回箭头（`layout.md › Guides and safe areas`）；
   - 页头高度固定 `64px`（单行标题）或 `72px`（含副标题），右侧最多 1 个实心主按钮，次要操作置于主按钮左侧，超过 3 个次要操作收进 `···` 溢出菜单（`buttons.md › Style`、`code-audit.md`）。
2. **侧边栏规范**（`sidebars.md › Best practices`）：
   - 层级严格不超过 **2 级**（分组标题 + 导航项，工作台项目使用披露三角折叠）；
   - 严禁放无效跳转路由（修复 `/status` 点击重定向 `/nodes` 造成空白闪烁的问题，直接导航至真实路由 `/nodes`）；
   - 底部只放低频状态（后端连接状态、主题切换、折叠按钮与当前用户），**不把高频核心业务操作放在侧栏最底端**（`sidebars.md › Desktop (macOS)`）；
   - 选中态统一使用 `--biliup-accent-soft` 浅底 + `--biliup-accent` 图标文字 + 左侧 `3px` 指示条。
3. **子导航、筛选与分页收敛**：
   - 页内视图切换：仅使用 Semi `<Tabs type="line">`（多内容面板）或 Semi `<RadioGroup type="button">`（2–4 项分段过滤，对应 Apple Segmented Control）；
   - 筛选下拉：全站统一 Semi `<Select>`，**严禁混用裸原生 `<select>`**（修复深色白底与视觉割裂）；
   - 分页器：全站收敛为 **1 套 Semi `<Pagination>`**（右对齐或居中对齐，页码带 `tabular-nums`），淘汰各页手写上一页/下一页拼接条。
4. **Tauri 桌面端专项约定**（`designing-for-macos.md`、`cross-platform.md › Tauri`）：
   - 保留原生系统窗口控制与标准缩放，支持 `Cmd/Ctrl + ,` 打开设置、`Cmd/Ctrl + K`（若提供搜索）、`Esc` 关闭最上层浮层、`Cmd/Ctrl + S` 在表单页/剪辑器保存；
   - 指针交互保持清晰 `:hover` 反馈与 Tooltip（`buttons.md › Content`），同时保证无悬停设备（触屏/键盘）功能完整。

---

## 6. 容器、浮层、表单与交互控件

> **依据**：`modality.md › Best practices`、`buttons.md › Style`、`buttons.md › Role`、`toggles.md › Desktop (macOS)`、`accessibility.md › Controls`。

### 6.1 三级容器决策树（严格继承 `app/ui/shell/sizes.ts`）

全站所有交互容器必须严格通过 `app/ui/shell` 封装导出（`FormPage`、`FormSheet`、`FormDialog`、`ShellFooter`），**禁止**新增自定义 `GlobalDialog`、裸 `<dialog>` 或绕过 ESLint 直调 Semi `Modal`/`SideSheet`：

| 容器 | 封装组件 | 固定宽度档位 | 适用场景 | 嵌套铁律 |
| --- | --- | --- | --- | --- |
| **独立页面** | `FormPage` | `max-width: 1280px` | 一级侧栏入口；复杂独立对象完整配置（投稿模板、Fleet 集群配置），需支持刷新/分享链接/后退 | 最多 2 层（入口页 → 对象页），无「取消」按钮，返回靠左上角箭头 |
| **右侧抽屉** | `FormSheet` | `sm: 448` / `md: 684` / `lg: 920`（Compact 全宽） | 列表项详情查看与编辑、附属配置（节点覆写、本机密钥、切片发布） | 抽屉内只能再开 1 个居中弹窗；**严禁抽屉叠抽屉** |
| **居中弹窗** | `FormDialog` | `sm: 480` / `md: 640` / `lg: 820`；媒体沉浸 `1120` | 一次性短任务（≤ 5 个字段）、破坏性二次确认、轻量选择器、视频播放 | **弹窗内禁止再开任何弹窗或抽屉**（`modality.md › Best practices`） |

> **历史遗留清理清单**：
> - `Outputs.tsx` 只保留一套基于 `FormSheet` 的 `PublishDrawer`，移除重复挂载的 `PublishOutput`；
> - `ShareRecording`、`WatchStage` 的裸 `<dialog>` 迁入 `FormDialog`；
> - 逐步淘汰 `GlobalDialog` 私有桥接，统一由 `FormDialog` 承接。

### 6.2 按钮层级、角色与底栏顺序

依据 `buttons.md › Style`、`buttons.md › Role` 与 `app/ui/shell/sizes.ts`：

1. **视觉层级（每视图最多 1–2 个实心主按钮）**：
   - **Primary（实心主按钮）**：`theme="solid" type="primary"` — 全屏或浮层中最核心的单一正向动作（如「保存修改」「新建直播间」「发布稿件」）。
   - **Secondary（常规描边/浅底按钮）**：`theme="light"` 或默认描边 — 次要操作（如「取消」「导出配置」「刷新」）。
   - **Tertiary（幽灵文字/图标按钮）**：`theme="borderless"` — 表格行内高频轻量动作、工具栏次级图标。
   - **Destructive（危险按钮）**：`type="danger"` — 仅用于删除、清空、强制停止、重置等不可逆破坏操作；**绝不**将破坏性按钮设为默认回车触发的 Primary 蓝色主按钮（`buttons.md › Role`）。
2. **浮层底栏严格统一（`ShellFooter`）**：
   - 左下角（可选）：辅助说明文字或低频次要操作（如「恢复默认」）；
   - 右下角固定顺序：**「取消」（左）+「具体动词实心主按钮」（右）**；
   - 修复 `PublishDrawer`、`FramePicker`、`MarkerControls` 中的按钮左右颠倒问题。
3. **提交期防误关与反馈**：
   - 任何带异步提交的 `FormDialog` / `FormSheet` 必须传入 `closable={!saving}`、`maskClosable={!saving}` 与 `confirmLoading={saving}`，防止保存中途关闭丢失状态（`modality.md › Best practices`）；
   - 按钮加载期保留清晰动词状态（如「保存中…」），并响应 `Enter` 键提交表单、`Esc` 键在非提交态关闭浮层（`buttons.md › Role`）。
4. **破坏性确认（`Popconfirm` / `FormDialog`）**：
   - 所有删除、注销、停止录制、清空日志类 `Popconfirm` **强制**配置 `okType="danger"` + 明确动词 `okText`（如「删除直播间」「停止录制」，禁止泛称「确定」）。
5. **控件最小点击热区**（`accessibility.md › Controls`、`buttons.md › Best practices`）：
   - 桌面端（Regular/Medium）：标准按钮高 `32px`，紧凑工具栏图标按钮 **默认 `28×28px`，绝对底线 `20×20px`**；
   - 移动端（Compact）：所有可点击控件热区 **默认 `44×44px`，绝对底线 `28×28px`**（可通过外扩不可见 padding 保持视觉紧凑而热区达标）。

### 6.3 表单、开关与单选规范

1. **标签布局**：统一通过 `usePageLabelPosition()`（桌面 `left` 固定标签宽，Compact 自动切 `top`）；字段说明统一使用 `extraText` 呈现，**字号严格锁定 `12px`（`--biliup-type-caption`）**，清除所有 42 处手写 `14px` 内联 `style` 包裹。
2. **开关 vs 复选框 vs 单选框**（`toggles.md › Desktop (macOS)`）：
   - **`Switch`（开关）**：用于「开启/关闭某项功能或模块」的高权重布尔设置（如启用录制、启用弹幕、开启自动投稿）；
   - **`Checkbox`（复选框）**：用于多选集合、层级从属选项（缩进表达依赖关系）或表格批量勾选；**严禁**在任何控制台页面使用裸 `<input type="checkbox">`；
   - **`Radio` / `Segmented`（单选）**：2–5 个互斥选项用单选组或分段按钮；超过 5 个选项一律改用 `<Select>`（`toggles.md › Radio buttons`）。
3. **共享枚举单一真源**：如 `downloader`（下载器列表）、`uploader`、`format` 等配置项，必须从唯一共享常量模块导入，彻底消除 `OverrideModal`（5 项）/ `global.tsx`（6 项）/ `StreamerEditor`（9 项）各写一套的漂移。
4. **登录页 `/login` 重构红线**：
   - 迁移为 `.tsx` 并接入统一 `--biliup-*` Token 与 `ThemeButton`；
   - 采用 Apple 网页登录美学：纯净中性画布 + 居中 `400px` 宽圆角 `16px` 浮起卡片 + 顶部产品标识与单行清晰标题；
   - 登录按钮置于 `<Form>` 内部支持回车直接提交；移除无效死链（`/terms`、`/privacy` 若无页面则不得展示可点击链接）。

---

## 7. 图标体系规范

> **依据**：`icons.md › Best practices`、`icons.md › Standard icons`。

当前代码库混用 4 套图标来源（`@douyinfe/semi-icons`、`lucide-react`、手写内联 `<svg>`、原始 Unicode/emoji），甚至在同一 16 行组件（`RuntimeHeader.tsx`）中混用 3 套，严重破坏视觉统一（`icons.md › Best practices`："Maintain visual consistency across all interface icons in your app — consistent size, level of detail, stroke thickness, and perspective"）。

### 7.1 单一图标体系收敛方案〔工程/视觉判断〕

- **全站目标唯一图标库：`lucide-react`**（理由：与 Apple SF Symbols 最接近的现代单色细线几何风格；浏览器 NLE 工作台已全面使用 `lucide-react`；支持按需 Tree-shaking 且无框架绑定）。
- **Semi 组件内置图标处理**：Semi 组件自带的内部小图标（如 `<Select>` 下拉箭头、`<Input showClear>` 清除键、`<Modal>` 关闭按钮）保持组件默认即可；**所有业务层显式渲染的图标**（侧栏导航、`<PageHeader>`、按钮前缀、表格行操作、状态徽章、空态、NLE 工具栏）统一使用 `lucide-react`，禁止新增 `@douyinfe/semi-icons` 业务引用。
- **彻底清零反模式**：
  - **严禁**在按钮、标题、状态标签、导航项中使用系统 Emoji（🔥/⚠️/✅/🎬/📁 等）或裸 Unicode 字符充当 UI 图标；
  - **严禁**手写重复通用概念的内联 `<svg>`（品牌 Logo 与第三方平台徽标除外，平台徽标统一收口在 `app/ui/icons/platforms.tsx` 并按统一 `viewBox="0 0 24 24"` 绘制）。

### 7.2 图标尺寸、线宽与无障碍标准

| 场景 | 尺寸 | `strokeWidth` | 颜色策略 |
| --- | --- | --- | --- |
| 表格行内 / 徽章 / 输入框前缀 / 按钮内图标 | `16px` | `1.75` | `currentColor`（跟随相邻文字自动反色与降权） |
| 侧边栏导航 / 常规工具栏 / `<PageHeader>` 返回 | `18px` | `1.75` | 默认 `--biliup-text-tertiary`，悬停 `--biliup-text-primary`，选中 `--biliup-accent` |
| `<PageHeader>` 页面徽标 / 引导列表项 | `20px` | `1.75` | `--biliup-accent` 或中性色 |
| 空态 / 无权限占位主图 | `36–48px` | `1.5` | `--biliup-text-tertiary`（克制单色，避免卡通插画堆砌） |

- **强制无障碍标注**（`icons.md › Best practices`、`accessibility.md`）：
  - 纯图标按钮**必须**同时具备 `aria-label` 与悬停 `<Tooltip>`；
  - 紧贴文字标签的装饰性图标添加 `aria-hidden="true"`，防止屏幕阅读器重复播报。

---

## 8. 反馈、视图四态与动效规范

> **依据**：`feedback.md › Best practices`、`loading.md › Best practices`、`loading.md › Showing progress`、`motion.md › Best practices`、`motion.md › Providing feedback`、`heritage.md › Feedback and dialog`。

### 8.1 反馈渠道分级（禁止同页混用 Toast 与 Notification）

依据 `feedback.md`（反馈强度必须与信息重要度匹配）：

| 重要级别 | 唯一指定组件 | 适用场景 | 停留与交互 |
| --- | --- | --- | --- |
| **L1：即时微反馈（非阻断）** | **Semi `Toast`**（全局唯一轻提示入口，顶部居中） | 「已复制链接」「已保存」「已加入下载队列」、常规接口轻量失败 | 成功/信息 `2.5s` 自动消失；错误 `4s` 且允许手动关闭；**全站逐步淘汰散落 `Notification`，严禁同文件混用** |
| **L2：就近内联状态（上下文内）** | **表单字段内联错误 / 页面顶部 `<Banner>`** | 字段校验不通过、节点连接断开、配置存在冲突、配额不足 | 紧贴出错字段或区域顶部，不挡住操作；包含具体修复方法或「重新连接」按钮 |
| **L3：必须决策（阻断确认）** | **`Popconfirm`（轻破坏）或 `FormDialog sm`（重破坏/多后果）** | 删除直播间、删除录像文件、强制重启服务、放弃未保存修改 | `okType="danger"` + 明确动词；仅对不可逆或高风险操作弹窗（`heritage.md › Forgiveness`） |

### 8.2 统一视图四态（消灭 6 套加载与报错写法）

每个异步数据视图（页面、抽屉、表格、面板）必须完整且一致地实现以下四种状态：

1. **Loading（加载态）**（`loading.md › Best practices`）：
   - 首屏尽量立刻展示页面骨架（`<PageHeader>` 始终先出），主体区使用 `<Skeleton>`（卡片/列表布局）或居中 `<Spin size="large" tip="加载中…" />`；
   - **禁止**裸渲染纯文本 `"Loading..."` 或 `"加载中"`；**禁止**返回 `null` 导致整个区域白屏闪烁；
   - 已知进度的操作（上传、转码、导出）使用**确定型进度条**（显示百分比与 `tabular-nums` 速率），未知时长使用不定型 `<Spin>`（`loading.md › Showing progress`）。
2. **Empty（空态）**（`writing.md › Best practices`）：
   - 统一使用封装组件 `<EmptyState>`（基于 Semi `<Empty>`）：单色简洁图标 + 1 句说明当前为何为空 + **1 个明确主 CTA 按钮**（如「添加第一个直播间」「新建剪辑项目」），让用户一眼知道下一步做什么。
3. **Error（错误态）**（`feedback.md › Best practices`、`writing.md › Best practices`）：
   - 统一使用 `<ErrorState>`（整页/面板加载失败）或 `<Banner type="danger">`（局部刷新失败）：清晰说明**失败原因 + 可行建议 + 必须提供「重试」按钮**，禁止只打印 `"加载失败"` 或吞掉异常。
4. **NoAccess（403 无权限态）**：
   - 统一由壳层 `<NoAccess>` 组件收口渲染（带当前角色说明与返回首页按钮），严禁各业务页各写一套无权限文案。

### 8.3 Apple 风格克制动效规范

依据 `motion.md › Best practices` 与 `motion.md › Providing feedback`：

- **时长与曲线 Token**〔工程/视觉判断〕：
  - `--biliup-ease-standard: cubic-bezier(0.25, 0.1, 0.25, 1);`（Apple 标准顺滑减速）
  - `--biliup-ease-out: cubic-bezier(0.16, 1, 0.3, 1);`（抽屉/弹窗进场）
  - `--biliup-duration-fast: 120ms;`（按钮 hover/active、图标切色、Tooltip）
  - `--biliup-duration-base: 180ms;`（侧栏折叠、Tab 指示条、手风琴展开）
  - `--biliup-duration-slow: 240ms;`（抽屉滑入、弹窗显隐；**严禁超过 300ms**，高频控件不加多余入场动画）
- **可打断性**：所有过渡均可随时被用户下一次点击/按键打断，不锁死界面（`motion.md › Providing feedback`）。
- **无障碍硬性响应**：

```css
@media (prefers-reduced-motion: reduce) {
  *, *::before, *::after {
    animation-duration: 0.01ms !important;
    animation-iteration-count: 1 !important;
    transition-duration: 0.01ms !important;
    scroll-behavior: auto !important;
  }
}
```

---

## 9. 文案、官方术语表与双语 i18n 规范

> **依据**：`writing.md › Getting started`、`writing.md › Best practices`、`buttons.md › Content`。

### 9.1 界面写作原则

1. **语气专业、平静、直接**：像 macOS 系统设置与 `developer.apple.com` 一样克制清晰；避免卖萌叹词（「哎呀！」「糟糕！」），避免第一人称「我们」（用「无法连接后端服务」而非「我们无法加载内容」，`writing.md › Best practices`）。
2. **按钮一律用明确动词**：使用「创建直播间」「保存配置」「删除录像」「开始投稿」，**禁止**模糊的「确定」「提交」「好的」（纯信息知晓弹窗可用「知道了」）；打开进一步输入窗口的桌面按钮可遵循 macOS 习惯或清晰动词（`buttons.md › Push buttons`）。
3. **表单提示与报错面向行动**：
   - 输入框占位符给具体格式示例（如 `https://live.bilibili.com/123456`），不重复标签名；
   - 报错说清怎么改（如「密码至少需要 8 位字符」优于「密码格式无效」，`writing.md › Best practices`）。
4. **中文排版标点统一**〔工程/视觉判断〕：
   - 中文句子内部统一使用全角标点（`：`、`（）`、`、`、`。`、`…`），严禁半角全角混配（如 `（...)`）；
   - 中文与英文/数字之间保持统一规范：正文与标签中保留半角空格或明确对齐规则（推荐中英数字间加 1 个半角空格，如 `B 站`、`共 12 个直播间`、`30 秒后重试`），品牌固有词 `biliup` 全小写、`WebUI` 大小写固定。

### 9.2 `biliup` 官方统一术语表〔工程/视觉判断〕

全站所有页面、侧栏、弹窗、文档与提示必须遵循下表，**彻底清除同义漂移**：

| 规范术语（唯一使用） | 禁用/淘汰写法 | 说明 |
| --- | --- | --- |
| **直播间** | 主播、房间、录制任务（指配置对象时） | 侧栏、列表、按钮统一称「直播间」（例：「添加直播间」「删除直播间」） |
| **录制会话** | 录播记录、下载记录 | 单次开播到下播产生的录制过程与录像分段集合 |
| **投稿模板** | 上传模板、发布模板 | 统一使用「投稿模板」（与 B 站领域心智一致） |
| **投稿**（面向 B 站上传）/ **导出**（本地成片） | 混用「发布」「上传」 | 生成本地成片称「导出」；提交至 B 站平台称「投稿」（切片页发往 B 站统一称「投稿切片」） |
| **成品** | 导出文件、输出物 | `/outputs` 统一称「成品」或「导出成品」 |
| **节点** | 服务器、Worker、实例（UI 表层） | Fleet 集群中的单台录传主机统一称「节点」 |
| **B 站** | B站、b站、哔哩哔哩（除正式全称） | 界面短词统一写 `B 站`（英文 `Bilibili`） |
| **MB / GB / MB/s** | 混用 MiB / GiB 与 MB / GB | UI 默认统一按十进制/常规可读单位 `KB / MB / GB` 与 `MB/s` 展示，除非底层技术日志注明字节精确值 |

### 9.3 NLE 剪辑工作台双语 i18n 硬性规定

- **零裸写字符串**：剪辑工作台内所有 Inspector 属性名、调音台标签、快捷键提示、工具栏标题、空态与报错**必须**全部走 `editorText(key, params)` 查表。
- **禁止双语混拼**：彻底消除 `"重置Exposure"`、`"之前的对话，3 turns"` 类中英拼接；所有带变量句子必须在 `zh-CN.json` 与 `en.json` 中使用完整占位符模板（如 `"重置 {name}"`、`"之前的对话（{count} 轮）"`）。
- **键集合强校验**：CI 必须校验 `zh-CN.json` 与 `en.json` 键集合完全一致（修复当前 30 个缺失的 `zh-CN.json` 键），缺键直接阻断合并。

---

## 10. 专业暗色画布（NLE 剪辑与回放）融合桥接

> **依据**：`dark-mode.md › Best practices`、`color.md › Best practices`、`heritage.md › Consistency`。

浏览器 NLE 工作台（`/workbench`）与回放页（`/replay`）作为专业媒体创作/审看环境，保留恒定暗色画布符合 Apple Final Cut Pro / Motion / Logic Pro 与 `dark-mode.md` 的专业工具范式，但**不能成为风格失控的法外之地**。

### 10.1 Studio Dark Token 桥接（与主控制台同源）

在 `app/ui/editor/workspace.module.css` 中，将编辑器私有变量显式映射并补全缺失变量（修复 `--accent`、`--text` 未定义缺陷）：

```css
.workspace {
  /* 与主控制台深色域保持同一套色相基因，仅背景更沉静以衬托视频画面 */
  --bg: #0d0d0f;
  --panel: #151518;
  --panel-2: #1c1c20;
  --raised: #242429;
  --border: rgba(255, 255, 255, 0.09);
  --border-strong: rgba(255, 255, 255, 0.16);
  --fg: #f5f5f7;
  --text: var(--fg);                 /* 补齐遗漏别名，防止消费端回退浏览器默认黑字 */
  --muted: #98989d;
  --dim: #6e6e73;
  --accent: #2997ff;                 /* 与主控制台深色品牌蓝完全一致 */
  --select: var(--accent);
  --select-soft: rgba(41, 151, 255, 0.18);
  --ok: #30d158;
  --warn: #ffd60a;
  --error: #ff453a;
  --radius: var(--biliup-radius-lg); /* 对齐 12px/6px，不再自造 10px/14px 孤立值 */
  --radius-sm: var(--biliup-radius-sm);
  --font: var(--biliup-font-sans);
  --mono: var(--biliup-font-mono);
  color-scheme: dark;
}
```

### 10.2 NLE 工作台必须修复的结构与交互缺陷

1. **修复 CSS 拼接顺序倒置**：重构 `workspace.module.css` 的模块拆分与导入顺序，确保基础规则（`styles.css`）永远位于功能模块（`mixer`、`export`、`inspector`）之前；立即修复 `audio/mixer/effects.tsx` 中 `#f87171` 覆盖在 `#c94a4a` 之上仅 `1.9:1` 对比度的红底红字问题，以及 `.source-export .input` 宽度被误覆写问题。
2. **工作台内部控件归一化**：
   - 收敛为 **1 套数值微调输入组件**（支持拖拽调值 + 双击键盘输入 + `tabular-nums`）；
   - 收敛为 **1 套暗色下拉选择器**（统一键盘上下键与 `Esc` 关闭）；
   - 收敛为 **1 套错误提示条**（统一内联错误与全局 `Toast`）；
   - 清理所有历史 Electron/macOS 窗口标题栏残留与死样式文件（如未被引用的 `editor.module.scss`）。
3. **边界清晰化**：
   - `/outputs` **迁出** `workspace.module.css`，彻底回归域 A（Console 浅/深色跟随，与 `ProjectLibrary.tsx` 视觉完全一致）；
   - `/workbench` 与 `/replay` 在控制台侧栏布局内展示时，紧凑视口顶栏同样保留 `60px` 左侧汉堡安全区。

---

## 11. 无障碍底线、工程门禁与分期收敛清单

> **依据**：`accessibility.md`、`code-audit.md`、`cross-platform.md`。

### 11.1 无障碍不可妥协底线（Quality Floor）

任何 PR 合并前必须满足全部 6 条底线：

1. **对比度**：常规文字（`< 18px`）与背景对比度 **≥ `4.5:1`**（小字号 `12–13px` 争取 `7:1`）；大标题（`≥ 18px` 粗体或 `≥ 24px` 常规）与关键 UI 边界/图标 **≥ `3:1`**（`accessibility.md › Color and contrast`）。
2. **键盘全链路可达**：所有按钮、导航、Tab、表格操作、表单、抽屉与弹窗均可通过 `Tab` / `Shift+Tab` / `Enter` / `Space` / `Esc` 完成操作；任何可聚焦元素必须有清晰 `:focus-visible` 轮廓（`2px solid var(--biliup-accent); outline-offset: 2px;`），严禁 `outline: none` 而不提供替代焦点环。
3. **非纯色编码**：所有状态指示（录制/在线/警告/错误/选中）必须同时具备图标/形状或文字标签，色盲用户不依赖色相也能 100% 辨别。
4. **四大系统偏好完整响应**：`prefers-color-scheme`、`prefers-reduced-motion: reduce`、`prefers-reduced-transparency: reduce`（含 `data-reduce-transparency`）、`prefers-contrast: more`。
5. **200% 浏览器缩放与窄屏存活**：在 `360px` 窄屏与桌面 `200%` 缩放下不出现正文截断、按钮重叠、水平页面溢出（表格/时间轴允许局部容器横向滚动）。
6. **语义 HTML 与 ARIA**：单页面唯一 `<main>`；标题层级连续（`h1` → `h2` → `h3`）；纯图标按钮带 `aria-label`；弹窗带 `role="dialog"` 与焦点陷阱（`FormDialog`/`FormSheet` 内置）。

### 11.2 自动化工程门禁（ESLint / Stylelint / CI 建议）〔工程/视觉判断〕

在现有 [`eslint.config.mjs`](eslint.config.mjs)（已禁用 `app/ui/shell/**` 外的直调 Semi `Modal`/`SideSheet`）基础上，增量开启以下门禁，防止风格回潮：

| 门禁项 | 检查方式 | 拦截目标 |
| --- | --- | --- |
| **浮层容器唯一化** | 扩展 `eslint.config.mjs` `no-restricted-syntax` | 禁止 `app/ui/shell/**` 之外出现裸 `<dialog>` 与 `GlobalDialog` 新增调用 |
| **图标库收敛** | ESLint `no-restricted-imports` | 禁止业务新代码导入 `@douyinfe/semi-icons`（存量按期清零） |
| **反馈入口收敛** | ESLint `no-restricted-imports` | 禁止同一文件同时导入 `Toast` 与 `Notification`，并逐步禁止新增 `Notification` |
| **样式安全与 Token 纪律** | Stylelint 或 CI 正则检查脚本 | 拦截 `var(--semi-grey-9)` 用于 `box-shadow`/遮罩；拦截业务样式硬编码 hex 颜色（`tokens.css` 白名单除外）；拦截未定义 CSS 变量引用；拦截半像素 `font-size`（如 `13.5px`） |
| **双语 i18n 完整性** | CI 单元测试 | 断言 `zh-CN.json` 与 `en.json` 键集合 100% 一致，杜绝漏翻译 |
| **内联样式收敛** | ESLint warning | 提醒新代码减少静态 `style={{...}}`，样式优先沉淀进 CSS Modules（保留动态定位/进度宽等运行时值） |

### 11.3 分期收敛路线图（对接当前 WebUI 审计问题）

| 阶段 | 优先级 | 核心改造任务 | 验收标准 |
| --- | --- | --- | --- |
| **Phase 1：消除破损与语义冲突** | **P0** | 1. 落地 `app/styles/tokens.css` 并全局设置 `color-scheme`；<br>2. 清零 29 处 `--semi-grey-9` 阴影/遮罩；<br>3. 全站统一「录制中 = 广播红、在线 = 绿、暂停 = 深琥珀字淡底」；<br>4. 修复 `/replay` 按钮 `1.7:1` 对比度、`RateChart` 暗色坐标轴、`QRcode` 白色静区、`/runtime` `<JSONTree>` 暗色、`ProcessingFlowEditor` `#e9e6f0`；<br>5. 修复移动端 `.burger` 遮挡 `/outputs`、`/workbench`、`/replay` 标题；<br>6. 修复 `workspace.module.css` 拼接顺序倒置、红底红字 `1.9:1` 与 `--accent`/`--text` 未定义。 | 浅/深色全路由无白块、无乳白遮罩、无文字对比度 < 4.5:1、无移动端顶栏遮挡、状态色 100% 一致。 |
| **Phase 2：统一骨架、浮层与体系边界** | **P1** | 1. 重构 `/login`（`.tsx`、接入统一 Token、`ThemeButton`、回车提交、移除死链）；<br>2. 将 `/outputs` 迁出 `workspace.module.css` 回归主控制台浅/深色体系，并删除重复 `PublishOutput`；<br>3. 所有控制台路由统一 `<PageHeader>`，消除嵌套 `<main>` 与 `/status` 重定向闪烁；<br>4. 收敛 14 断点为 `640 / 960`、收敛 1 套 `<Pagination>` 与 Semi `<Select>`；<br>5. 补全 6 处浮层 `closable={!saving}`、4 处破坏性 `Popconfirm` 的 `okType="danger"` + 动词 `okText`、修正倒置按钮顺序；<br>6. 抽离 `downloader` 单一真源，补齐 30 个 `zh-CN.json` 键与消除中英混拼。 | 4 套割裂视觉归并为「Console + Studio Canvas」两域；所有表单/浮层交互一致；NLE 中文 100% 覆盖。 |
| **Phase 3：精细打磨与门禁固化** | **P2** | 1. 业务图标全面收敛至 `lucide-react` 并清零装饰 emoji；<br>2. 统一 `Toast` 反馈与 `<EmptyState>` / `<ErrorState>` 四态组件；<br>3. 清除半像素字号、非常规字重与 42 处 `14px` `extraText` 内联包裹，补齐全部 `tabular-nums`；<br>4. 为吸顶 `PageHeader` 与 `body.app-has-bg` 接入规范毛玻璃 + `prefers-reduced-transparency` 降级；<br>5. 统一官方术语表与中文全角标点；<br>6. 将 Stylelint / ESLint / i18n 键校验纳入 CI。 | 任意新 PR 自动受风格门禁保护，全站达到 Apple Web / macOS 工具级完成度。 |

### 11.4 PR Review 10 项速查清单

提交任何涉及 `app/` 样式或 UI 的 PR 前，请逐项勾选：

- [ ] **外观域正确**：控制台页完整支持浅色与深色切换；仅 `/workbench` / `/replay` / 沉浸播放器使用深色画布。
- [ ] **零硬编码色与安全阴影**：全部消费 `--biliup-*` / `--semi-color-*`，未使用 `--semi-grey-9` 画阴影或遮罩。
- [ ] **状态色一致且双编码**：录制中=红、在线=绿、暂停=深琥珀、错误=红、空闲=灰，且均有文字或图标辅助。
- [ ] **排印与数值稳固**：无半像素字号与非标字重，实时速率/时长/计数/页码均启用 `tabular-nums`。
- [ ] **容器与底栏合契**：浮层全部通过 `FormDialog` / `FormSheet`，底栏左「取消」右动词实心主按钮，异步提交带 `closable={!saving}`，破坏性操作带 `danger`。
- [ ] **响应与安全区**：仅使用 `640px` / `960px` 断点或 `@container`，Compact 下无汉堡按钮遮挡与水平溢出。
- [ ] **图标与材质克制**：使用 `lucide-react`（无 emoji 充图标），毛玻璃仅用于浮动功能层且含降低透明度降级。
- [ ] **四态完备**：Loading、Empty（带主 CTA）、Error（带原因与重试）、NoAccess 均有清晰实现。
- [ ] **文案合规**：符合官方术语表（直播间/投稿模板/B 站），按钮为动词，中英标点规范，NLE 双语键齐全。
- [ ] **无障碍过关**：对比度 ≥ 4.5:1、键盘 Tab/Esc 可用、可见 `:focus-visible`、响应 `prefers-reduced-motion`。
