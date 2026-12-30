//! 应用入口模块：初始化 rgpui，挂载主窗口、托盘与全局截图热键。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod autostart;
mod capture;
mod cli;
mod config;
mod diagnostics;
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
mod watchdog;
mod window;

use std::{cell::RefCell, rc::Rc, time::Duration};

use rgpui::{App, Bounds, Entity, WindowHandle, prelude::*, px, size};
use rgpui_platform::application;

use crate::{
    app::RupixApp,
    diagnostics as diag,
    hotkey::HotkeyKind,
    i18n::{tr, tr_fmt},
    watchdog as wd,
};

/// 启动后延迟重注册全局热键的等待时间：避开开机自启、输入法与 Explorer 初始化高峰。
const HOTKEY_RETRY_DELAY: Duration = Duration::from_secs(5);
/// 上次异常退出提示的延迟：等托盘与事件循环就绪后再弹系统通知。
const DIAG_NOTIFY_DELAY: Duration = Duration::from_millis(1500);

// 检查器全局动作：F12 开关右侧 inspector 面板。
// 仅调试构建（或显式 --features inspector）编译，release 默认剥离。
#[cfg(any(feature = "inspector", debug_assertions))]
use rgpui::actions;
#[cfg(any(feature = "inspector", debug_assertions))]
actions!(inspector, [ToggleInspector]);

/// 程序入口：诊断初始化 → 守护/CLI 早分发 → 单例与图形界面。
fn main() {
    // 诊断最先初始化：覆盖守护、CLI 与 GUI 全部路径，任何崩溃都能留痕。
    diag::init();

    // 守护模式优先分发：不进 rgpui 事件循环，也不抢主程序单实例锁。
    if wd::is_watchdog_invocation() {
        std::process::exit(wd::run_watchdog());
    }
    // CLI 早分发：不进 rgpui 事件循环，也不受单例守卫限制（允许与托盘进程并存）。
    if cli::is_cli_invocation() {
        std::process::exit(cli::run_cli());
    }
    // 单例守卫：已有实例在跑则唤醒它（显示设置窗 + 通知），避免静默退出。
    let Ok(guard) = rgpui::SingleInstance::acquire("rupix") else {
        diag::log("已有实例在运行，发送激活信号并退出");
        let _ = rgpui::single_instance::send_activate_to_existing("rupix");
        return;
    };
    // 守卫必须存活整个进程期，且要在 app.run 闭包内注册激活回调，故泄漏为静态引用。
    let guard: &'static rgpui::SingleInstance = Box::leak(Box::new(guard));
    // 主 GUI 会话开始：判定上次是否异常终止，并写 running 标记供守护读取。
    let last_abnormal = diag::begin_gui_session();
    // 可选守护：仅用户开启自动恢复且非守护拉起的子进程时派发。
    if wd::should_spawn_watchdog() {
        wd::spawn_for_current_process();
    }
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
        // 正常退出时落盘 clean 标记：守护据此安静结束，下次启动也不会误报异常。
        std::mem::forget(cx.on_app_quit(|_cx| async {
            diag::mark_clean_exit("app_quit");
        }));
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
        // 建窗失败属于环境级故障（无显示服务 / 资源耗尽）：没有主窗口就挂不了托盘与热键。
        // release 无控制台，仅 eprintln 会彻底静默，故记日志 + 原生弹窗告知原因与日志位置。
        let main_win: WindowHandle<RupixApp> = match opened {
            Ok(handle) => handle,
            Err(error) => {
                let body_key = if diag::enabled() {
                    "diag.fatal_body"
                } else {
                    "diag.fatal_body_off"
                };
                let body = tr_fmt(
                    body_key,
                    &[
                        ("error", &error.to_string()),
                        ("log", &diag::log_path_display()),
                    ],
                );
                diag::show_fatal_error(&tr("diag.fatal_title"), &body);
                diag::mark_clean_exit("window_open_failed");
                return;
            }
        };
        // 建窗闭包同步执行，正常路径下必有实体；取不到同样按环境故障可见化。
        let Some(main) = main_cell.borrow().clone() else {
            let body_key = if diag::enabled() {
                "diag.fatal_body"
            } else {
                "diag.fatal_body_off"
            };
            let body = tr_fmt(
                body_key,
                &[
                    ("error", &tr("diag.main_view_missing")),
                    ("log", &diag::log_path_display()),
                ],
            );
            diag::show_fatal_error(&tr("diag.fatal_title"), &body);
            diag::mark_clean_exit("main_view_missing");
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

        // 重复启动时由已有实例显示设置窗并提示，不再让用户对着「双击没反应」发懵。
        let activate_win = main_win;
        guard.on_activate(cx, move |cx| {
            diag::log("收到另一实例的激活信号，显示设置窗口");
            crate::tray::show_main_window(cx, activate_win);
            let _ = cx.show_notification(
                &tr("diag.instance_active_title"),
                &tr("diag.instance_active_body"),
            );
        });
        // 上次会话未正常结束：延迟弹通知交代原因与日志位置（守护拉起时文案区分）。
        if last_abnormal {
            let log_path = diag::log_path_display();
            let recovered = wd::was_launched_by_watchdog();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(DIAG_NOTIFY_DELAY).await;
                cx.update(|cx| {
                    let title = tr(if recovered {
                        "diag.recovered_title"
                    } else {
                        "diag.abnormal_title"
                    });
                    let body = tr_fmt(
                        if recovered {
                            "diag.recovered_body"
                        } else {
                            "diag.abnormal_body"
                        },
                        &[("log", &log_path)],
                    );
                    diag::log(&format!("异常退出提醒已展示：{title}"));
                    let _ = cx.show_notification(&title, &body);
                });
            })
            .detach();
        }
        diag::log("GUI 启动完成，托盘与全局热键已挂载");
        cx.activate(true);
    });
}
