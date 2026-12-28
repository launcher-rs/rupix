//! 应用入口模块：初始化 rgpui，挂载主窗口、托盘与全局截图热键。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod autostart;
mod capture;
mod cli;
mod config;
mod export;
mod hotkey;
mod i18n;
mod ocr;
mod overlay;
mod picker;
mod shapes;
mod toast;
mod tray;
mod viewer;
mod window;

use std::{cell::RefCell, rc::Rc, time::Duration};

use rgpui::{App, Bounds, Entity, WindowHandle, prelude::*, px, size};
use rgpui_platform::application;

use crate::{app::RupixApp, hotkey::HotkeyKind};

/// 启动后延迟重注册全局热键的等待时间：避开开机自启、输入法与 Explorer 初始化高峰。
const HOTKEY_RETRY_DELAY: Duration = Duration::from_secs(5);

// 检查器全局动作：F12 开关右侧 inspector 面板。
// 仅调试构建（或显式 --features inspector）编译，release 默认剥离。
#[cfg(any(feature = "inspector", debug_assertions))]
use rgpui::actions;
#[cfg(any(feature = "inspector", debug_assertions))]
actions!(inspector, [ToggleInspector]);

/// 程序入口：带截图参数走命令行（截图后退出），无参数进图形界面。
fn main() {
    // CLI 早分发：不进 rgpui 事件循环，也不受单例守卫限制（允许与托盘进程并存）。
    if cli::is_cli_invocation() {
        std::process::exit(cli::run_cli());
    }
    // 单例守卫：已有实例在跑（托盘常驻）则直接退出，避免热键冲突与重复托盘图标。
    // 守卫必须存活整个进程期，故意泄漏持有到进程结束。
    let Ok(_guard) = rgpui::SingleInstance::acquire("rupix") else {
        return;
    };
    std::mem::forget(_guard);
    let app = application();
    // 休眠唤醒会让部分热键注册失效：经 Application 挂载唤醒回调（必须在 app.run 之前），
    // 用 Rc 桥接建窗后才能拿到的主视图实体。
    let wake_main_cell: Rc<RefCell<Option<Entity<RupixApp>>>> = Rc::new(RefCell::new(None));
    let wake_main_for_event = wake_main_cell.clone();
    app.on_system_wake(move |cx| {
        if let Some(main) = wake_main_for_event.borrow().as_ref() {
            crate::app::refresh_hotkeys(cx, main, false);
        }
    });
    app.run(move |cx: &mut App| {
        // 初始化主题与内置组件（HotkeyInput / Input 等依赖它）。
        rgpui::init_all(cx);
        // 语言初始化必须在建窗前：窗口标题与状态文案都走词表。
        i18n::init();

        // 启用默认 inspector 面板，F12 开关。
        // 与 rgpui 库侧保持同条件编译：release 默认无检查器代码、零成本。
        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            cx.enable_default_inspector();
            cx.on_global_action(ToggleInspector, Some("f12"), |window, cx| {
                window.toggle_inspector(cx);
            });
        }

        // 读取用户保存的热键（区域 / 全屏 / 取色各一个），首次运行使用默认值。
        let region_hotkey = hotkey::load_hotkey_string(HotkeyKind::Region);
        let full_hotkey = hotkey::load_hotkey_string(HotkeyKind::Full);
        let picker_hotkey = hotkey::load_hotkey_string(HotkeyKind::Picker);

        // 热键注册：统一入口，启动 / 延迟重试 / 系统唤醒 / 托盘重试共用同一套逻辑。
        let boot_errors = hotkey::register_all_hotkeys(cx);
        let boot_error = if boot_errors.is_empty() {
            None
        } else {
            Some(boot_errors.join("; "))
        };

        // 主窗口实体需要在构建闭包外使用，用容器带出来。
        let main_cell: Rc<RefCell<Option<Entity<RupixApp>>>> = Rc::new(RefCell::new(None));
        let main_cell_for_build = main_cell.clone();
        let region_for_build = region_hotkey.clone();
        let full_for_build = full_hotkey.clone();
        let picker_for_build = picker_hotkey.clone();
        let boot_error_for_build = boot_error.clone();
        // 三张热键卡片 + 截图行为两项，默认窗口加高到 480，保证截图 Tab 不用滚动。
        let bounds = Bounds::centered(None, size(px(560.), px(480.)), cx);
        let opened = cx.open_window(
            rgpui::WindowOptions {
                window_bounds: Some(rgpui::WindowBounds::Windowed(bounds)),
                titlebar: Some(rgpui::TitlebarOptions {
                    title: Some(i18n::tr("app.window_title").into()),
                    ..Default::default()
                }),
                // 设置窗口平时不需要显示：启动即隐藏到托盘，
                // 用户经托盘菜单 / 图标点击再打开，快捷键截图不受影响。
                show: false,
                focus: false,
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| {
                    RupixApp::new(
                        window,
                        cx,
                        region_for_build,
                        full_for_build,
                        picker_for_build,
                        boot_error_for_build,
                    )
                });
                *main_cell_for_build.borrow_mut() = Some(view.clone());
                // 关闭按钮只隐藏到托盘，不退出进程（退出走托盘菜单）。
                window.on_window_should_close(cx, |window, _| {
                    window.hide_window();
                    false
                });
                view
            },
        );
        // 建窗失败属于环境级故障（无显示服务 / 资源耗尽）：没有主窗口就挂不了托盘与热键，
        // 打印原因后让事件循环自行结束，不用 expect 把用户砸进崩溃弹窗。
        let main_win: WindowHandle<RupixApp> = match opened {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("打开 Rupix 主窗口失败：{error}");
                return;
            }
        };
        // 建窗闭包同步执行，正常路径下必有实体；取不到同样按环境故障退出。
        let Some(main) = main_cell.borrow().clone() else {
            eprintln!("Rupix 主视图未初始化，放弃启动");
            return;
        };

        // 托盘常驻：截图入口与退出都走这里；热键注册失败时多出重试入口。
        tray::setup_tray(cx, main_win, main.clone(), boot_error.is_some());
        let boot_msg = match &boot_error {
            None => i18n::tr_fmt(
                "app.boot_ready",
                &[
                    ("region", &region_hotkey),
                    ("full", &full_hotkey),
                    ("picker", &picker_hotkey),
                ],
            ),
            Some(detail) => detail.clone(),
        };
        main.update(cx, |view, cx| view.set_status(&boot_msg, cx));
        // 窗口默认隐藏，状态栏错误用户看不到：改用系统通知告知快捷键未生效。
        if boot_error.is_some() {
            let _ = cx.show_notification(
                &i18n::tr("hotkey.failed_title"),
                &i18n::tr("hotkey.failed_body"),
            );
        }
        // 开机 5 秒后幂等重注册：避开自启 / 输入法 / Explorer 初始化高峰，自愈竞态。
        let retry_main = main.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(HOTKEY_RETRY_DELAY).await;
            cx.update(|cx| crate::app::refresh_hotkeys(cx, &retry_main, true));
        })
        .detach();
        // 把主视图实体交给启动前注册的休眠唤醒回调。
        *wake_main_cell.borrow_mut() = Some(main.clone());
        cx.on_global_hotkey(move |id, cx| {
            // 按编号分发截图种类，其他全局热键（若有）忽略。
            if id == HotkeyKind::Region.id() {
                tray::trigger_capture(cx, main_win, main.clone(), false);
            } else if id == HotkeyKind::Full.id() {
                tray::trigger_capture(cx, main_win, main.clone(), true);
            } else if id == HotkeyKind::Picker.id() {
                tray::trigger_picker(cx, main_win, main.clone());
            }
        });

        cx.activate(true);
    });
}
