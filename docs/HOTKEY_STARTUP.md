# 开机后全局热键偶发失效：分析与自愈方案

## 1. 现象

开机登录后，托盘里已经能看到 Rupix，但按截图 / 取色等全局快捷键偶尔没有反应；点开软件窗口后，快捷键又恢复正常。并非每次开机都复现。

## 2. 成因

Windows 全局热键生效需要三个条件同时成立：**系统注册成功 + 窗口消息循环在跑 + 按键消息能投递到该窗口**。托盘图标出现只代表进程与托盘图标已建立，不代表三者都满足。开机最初几十秒存在以下竞态：

1. **独占注册抢占**：`RegisterHotKey` 全系统独占，同一组合键先注册者胜，后注册者返回 `ERROR_HOTKEY_ALREADY_REGISTERED`。开机自启程序、输入法、厂商工具并发启动，命中同一组合键时结果取决于时序。
2. **完整性级别（UIPI）**：管理员权限窗口在前台时，普通权限进程注册的热键可能收不到按键。开机阶段更容易出现提权窗口、UAC 提示。
3. **键盘钩子链**：部分启动器用 `WH_KEYBOARD_LL` 低层钩子而非 `RegisterHotKey`；开机时输入法 / 杀软 / 其他启动器先后挂链，后挂者可能吞键，钩子超时也会被系统摘除。
4. **会话与 Explorer 重建**：热键绑定在具体 HWND 上；登录初期 Explorer 重启、任务栏重建、`ctfmon` 输入法服务延迟加载，都可能让按键丢失在输入栈中。

「点开窗口就好了」是因为这类工具在窗口显示 / 激活时通常会重跑一次热键注册或重装钩子，把竞态状态重置，同时完成与当前桌面会话的同步。

## 3. rupix 原有缺口与落地位置

原有实现：`src/main.rs` 启动时一次性调用三次 `apply_global_hotkey` 注册热键，失败只汇总进 `boot_errors` 写状态栏；窗口常驻隐藏，用户看不到错误，也没有延迟重试或唤醒重注册。`src/hotkey.rs` 的 `apply_global_hotkey` 已做「先注销再注册」，天然幂等，适合作重试基础。

本方案已从 Rucap 移植并落地在 `src/hotkey.rs`（`register_all_hotkeys`）、`src/app.rs`（`hotkey_error`、`set_hotkey_error`、`schedule_hotkey_refresh`、`refresh_hotkeys`）、`src/tray.rs`（`MENU_HOTKEY_RETRY`、`tray_menu`、`refresh_labels`）、`src/main.rs`（`HOTKEY_RETRY_DELAY`、`on_system_wake`）与 `src/i18n.rs` 词表。

## 4. 方案

### 4.1 统一注册入口

三次注册收敛为 `register_all_hotkeys(cx) -> Vec<String>`，返回失败项文案（空表示成功）。启动、延迟重试、系统唤醒、托盘手动重试与改键后复检共用同一入口；每项仍走 `apply_global_hotkey` 的「先注销再注册」，重复调用安全。

### 4.2 延迟重注册

启动后延迟 5 秒执行一次幂等重注册，避开开机自启高峰与输入法 / Explorer 初始化窗口。此时若原先失败的热键注册成功，清掉错误状态并提示「快捷键已恢复」。

### 4.3 系统唤醒重注册

通过 `Application::on_system_wake` 在系统从休眠唤醒后重注册一遍（休眠 / 唤醒会让部分热键注册失效）。该回调只在有错误且本次恢复时发提示，日常唤醒静默重试，不弹通知打扰。

### 4.4 失败可见与手动重试

- `RupixApp` 增加 `hotkey_error: Option<String>` 记录最近一次注册失败摘要。
- 启动阶段注册失败时：状态栏显示错误摘要，同时弹系统通知（窗口默认隐藏，用户看不到状态栏），托盘菜单追加「热键异常 · 点此重试」。
- 点托盘重试后立即重注册，成功 / 失败都用系统通知反馈，托盘入口随状态同步出现或消失。
- 设置页改键成功后若处于异常态，延迟 200ms 重检全部热键，防止「问题已解决但托盘仍显示异常」。
- 文案走 `src/i18n.rs` 中英词表，与现有 UI 一致。

### 4.5 依据的框架能力

rgpui 1.9.0 / rgpui-windows 1.9.0 已提供：`App::register_global_hotkey` / `unregister_global_hotkey`、`Application::on_system_wake`、`App::show_notification`、`App::set_tray_menu`。无需升级 rgpui，也无需新增依赖。

## 5. 边界与后续

- **框架限制**：rgpui-windows 未暴露 `TaskbarCreated` 广播，Explorer 重启后无法立即感知；延迟重注册 + 托盘手动重试可覆盖绝大多数场景。
- **需要用户配合**：hotkey 被其他程序永久占用时，需要到「设置 → 快捷键」改键；UIPI 导致的失效需要以管理员身份运行 rupix（或把启动项改为「以最高权限运行」的计划任务），程序不能自行提权。

## 6. 验证

- `cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test`。
- 手动模拟：把某个热键先让其他程序占用后启动 rupix，确认通知出现、托盘出现重试项；释放占用后点重试，确认提示恢复且热键生效。
