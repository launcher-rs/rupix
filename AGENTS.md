# AGENTS.md — Rupix · 拾景 AI 协作规范

本文件面向所有参与本项目的人类与 AI 协作者（Codex / Muse / opencode 等）。
凡修改本仓库代码，必须遵守以下规范。

## 1. 项目简介

- 项目名：**Rupix（拾景）**
- 定位：基于 **Rust + rgpui** 的轻量级跨平台截图工具。
- 理念：**看到 → 截取 → 留存**，从屏幕中拾取所见之景。
- 技术栈：`rgpui`（UI 渲染与交互）+ `rgpui-platform`（跨平台窗口 / 事件）。
- 入口：`src/main.rs`；包配置：`Cargo.toml`（`edition = "2024"`）。

## 2. 构建 / 检查命令

所有命令均在 `rupix/` 目录下执行：

```bash
cargo run              # 本地运行
cargo build --release  # 发布构建
cargo fmt --check      # 格式检查（提交前必须通过）
cargo clippy -- -D warnings  # lint 检查（提交前必须通过）
cargo test             # 运行测试（如有）
```

- 不要升级 `rgpui` 大版本，除非用户明确要求。
- 离线 OCR（`src/ocr.rs`）走 `rusto-rs` 0.4（与 rujian / rucap 同源，`features = ["uniffi"]` 取 Mutex 包装的 `Send + Sync` 引擎）：纯 Rust 推理后端 `rusto-nn`，默认模型 PP-OCRv6 tiny 三件套（`ppocrv6_tiny_det.rten` / `ppocrv6_tiny_rec.rten` / `ppocrv6_dict.txt`，约 6.4MB），保留设置页「手动指定三文件 / 默认目录自动发现 / `--features bundled-ocr-models` 内嵌」三来源；2026-12-29 实测替换原 `ocr-rs`（C++ MNN + 21MB 模型）。`scripts/download-ocr-models.ps1` 默认走 hf-mirror 并回退 huggingface.co，`build.rs` 同步三件套到输出目录旁 `models/`。
- 全局热键自愈（从 rucap 移植，见 `docs/HOTKEY_STARTUP.md`）：`hotkey::register_all_hotkeys` 幂等注册入口 + 启动 5 秒延迟重注册 + `Application::on_system_wake` 唤醒重注册 + 失败态系统通知与托盘「热键异常 · 点此重试」+ 改键后延迟复检；通知只在「正常 ↔ 异常」切换时弹，避免打扰。
- 新增第三方依赖前，先说明理由，优先使用标准库与 rgpui 内建能力。

## 3. 代码风格

- 使用 `cargo fmt` 默认风格，4 空格缩进。
- 文件 / 模块按功能划分：`config.rs`（统一配置：exe 旁单个 `rupix-config.json`）/ `capture.rs`（多显示器逐屏首帧捕获、全屏拼接 + 截图后统一收尾）/ `overlay.rs`（区域选择浮层，多屏各一层、含窗口吸附）/ `viewer.rs`（预览标注）/ `export.rs`（烧录保存复制，跨平台系统字体加载）/ `shapes.rs`（矢量标注模型与颜色预设）/ `picker.rs`（屏幕取色，多屏各一层）/ `toast.rs`（截图保存提示：右下角胶囊，1.6 秒自动消失、不抢焦点、排除出抓屏）/ `window.rs`（顶层窗口枚举 / 命中，Windows，桌面物理坐标；其他平台空实现；另含自身窗口排除抓屏）/ `hotkey.rs`（快捷键：录制值转按键串、持久化、幂等注册与全量重注册）/ `tray.rs`（托盘：截图 / 编辑最近一张 / 打开图片编辑 / 设置 / 退出）/ `app.rs`（设置窗口：截图入口（含编辑最近一张）/ 截图行为开关（截图后自动复制到剪贴板、截图后打开编辑窗，持久化在统一配置）/ 快捷键 / 保存 / OCR 模型 / 通用（语言、开机启动、诊断日志开关与目录、异常自动恢复）/ 关于）/ `cli.rs`（命令行截图：全屏 / 区域直存 PNG）/ `i18n.rs`（界面语言：中英内置，外部语言文件扩展）/ `ocr.rs`（离线 OCR：rusto-rs + PP-OCRv6 tiny，内嵌/默认目录/手动三文件三处来源，后台识别底图并落成文字标注）/ `autostart.rs`（开机启动：Windows 注册表 Run / macOS LaunchAgents / Linux XDG autostart）/ `diagnostics.rs`（可开关/可自定义目录的诊断日志，默认系统应用数据目录；panic 崩溃回溯、会话状态标记、启动失败弹窗与上次异常退出判定）/ `watchdog.rs`（可选崩溃自动恢复守护：隐藏 `--watchdog` 子进程、异常拉起与重启限流）。新增模块同步更新此行。
- 公开 API 必须有文档注释，内部复杂逻辑必须有行内注释。
- 错误处理优先返回 `anyhow::Result` / `std::io::Result` 或自定义错误枚举，禁止在库逻辑中直接 `unwrap()` / `expect()`（示例与测试代码除外）。
- UI 文案默认中文，预留英文国际化接口。

## 4. 中文注释规范（强制）

> **本项目要求：所有新增与修改的 Rust 代码，必须添加中文注释。**

### 4.1 强制要求

1. **模块级**：每个文件顶部必须有 `//!` 中文模块注释，说明该模块的职责。
2. **公开项**：每个 `pub struct / pub enum / pub fn / pub trait / pub mod` 必须有 `///` 中文文档注释，说明用途、参数、返回值。
3. **复杂逻辑**：关键算法、平台相关分支（Windows / macOS / Linux）、rgpui 生命周期回调，必须用 `//` 中文行内注释解释“为什么这么做”。
4. **注释语言**：一律使用简体中文。专有名词（Screenshot、Clipboard、rgpui、View 等）可保留英文原词，但解释部分用中文。

### 4.2 示例

```rust
//! 应用入口模块：负责初始化 rgpui 应用并挂载根视图。

/// 应用全局状态，保存当前截图模式与选区。
pub struct AppState {
    /// 当前截图模式：全屏 / 区域 / 窗口
    pub mode: CaptureMode,
}

/// 进入区域截图模式。
///
/// # 参数
/// - `cx`: rgpui 上下文，用于更新视图状态。
pub fn enter_region_capture(cx: &mut Context<AppState>) {
    // 先清空旧选区，避免上一轮残留影响本次交互。
}
```

### 4.3 检查清单（提交前自查）

- [ ] 新文件有 `//!` 中文模块注释？
- [ ] 新增 `pub` 项有 `///` 中文文档注释？
- [ ] 平台分支 / 回调 / 算法关键步骤有中文行内注释？
- [ ] `cargo fmt --check` 与 `cargo clippy` 通过？

未满足以上要求时，视为未完成，禁止声称“已完成”。

## 5. 提交规范

- 提交信息使用中文简述，格式：`<类型>: <简述>`，类型可选 `feat / fix / docs / refactor / chore`。
- 示例：`feat: 实现区域截图选区拖拽`、`docs: 补充拾景命名说明`。
- 一次提交只做一件事，保持 diff 最小化。

## 6. AI 协作注意事项

- 修改前先 `Read` 相关文件，禁止凭空编造 API；对不确定的 rgpui API，先查阅本地依赖源码或文档再下结论。
- 优先编辑已有文件，禁止随意新增文件；新增模块需同步更新本文件 §3 中的模块划分说明。
- 回答用户时使用简体中文，简洁直接，引用代码时标注 `文件路径:行号`。
