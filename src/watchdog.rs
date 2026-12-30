//! 崩溃自动恢复守护模块：可选的轻量外部看门狗，异常退出后重新拉起主程序。
//!
//! 进程无法在自身崩溃后重启自己，因此当用户在设置页开启「异常退出后自动恢复」后，
//! 主进程启动时用同一个可执行文件派发一个隐藏的 `--watchdog <pid>` 子进程。
//! 守护进程只轮询目标 PID 与会话状态文件：
//!
//! - 主进程正常退出（`clean:` 标记）或用户关闭了开关 / 日志 / 改了日志目录 → 守护自行结束；
//! - 主进程 panic / 被强杀（状态仍是 `running:`）→ 延迟后重新拉起，并限制单位时间内重启次数；
//! - 守护自身持有独立单实例锁 `rupix-watchdog`，避免重复启动造成多个守护并存。

use std::{
    env,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use crate::{config, diagnostics};

/// 守护模式命令行参数（隐藏入口，不写进用户帮助文案）。
const WATCHDOG_ARG: &str = "--watchdog";
/// 标记「本进程由守护拉起」的环境变量，防止子进程再次派生守护。
const CHILD_ENV: &str = "RUPIX_WATCHDOG_CHILD";
/// 守护自身的单实例标识（与主程序 `rupix` 互不冲突）。
const WATCHDOG_INSTANCE_ID: &str = "rupix-watchdog";
/// 轮询目标进程存活的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// 异常退出后重新拉起前的等待时间（留出锁与系统资源释放窗口）。
const RESTART_DELAY: Duration = Duration::from_millis(1500);
/// 连续重启统计窗口。
const RESTART_WINDOW: Duration = Duration::from_secs(60);
/// 统计窗口内最多自动拉起次数，防止反复崩溃导致启动风暴。
const MAX_RESTARTS: usize = 3;
/// Windows `CREATE_NO_WINDOW`：隐藏守护进程控制台，避免闪黑框。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 当前是否为守护模式调用（必须早于普通 CLI 分发处理）。
pub fn is_watchdog_invocation() -> bool {
    env::args().nth(1).as_deref() == Some(WATCHDOG_ARG)
}

/// 本次 GUI 启动是否由守护进程拉起（用于区分「自动恢复」与「手动打开」的通知文案）。
pub fn was_launched_by_watchdog() -> bool {
    env::var_os(CHILD_ENV).is_some()
}

/// 本次 GUI 启动是否应派生守护进程。
///
/// 需同时满足：用户已开启自动恢复与诊断日志、且本进程不是守护拉起的子进程。
/// 自动恢复依赖会话状态文件，日志关闭时没有状态可判定，因此不派生守护。
pub fn should_spawn_watchdog() -> bool {
    let cfg = config::load();
    cfg.recovery.auto_restart && cfg.logging.enabled && !was_launched_by_watchdog()
}

/// 为当前主进程派生隐藏守护进程（失败只记日志，不影响主程序启动）。
pub fn spawn_for_current_process() {
    let exe = match env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            diagnostics::log(&format!("watchdog: 取程序路径失败，未启用守护：{error}"));
            return;
        }
    };
    let mut command = Command::new(exe);
    command
        .arg(WATCHDOG_ARG)
        .arg(std::process::id().to_string())
        .env_remove(CHILD_ENV);
    apply_hidden_flags(&mut command);
    match command.spawn() {
        Ok(_) => diagnostics::log("watchdog: 已启动自动恢复守护"),
        Err(error) => diagnostics::log(&format!("watchdog: 启动守护失败：{error}")),
    }
}

/// 守护模式入口：解析目标 PID 并持续监控，返回进程退出码。
pub fn run_watchdog() -> i32 {
    // 独立单实例锁：即便异常情况下多次派发，也只保留一个守护。
    let Ok(guard) = rgpui::SingleInstance::acquire(WATCHDOG_INSTANCE_ID) else {
        diagnostics::log("watchdog: 已有守护在运行，本实例退出");
        return 0;
    };
    let guard: &'static rgpui::SingleInstance = Box::leak(Box::new(guard));
    let _ = guard;

    let Some(target_arg) = env::args().nth(2) else {
        diagnostics::log("watchdog: 缺少目标 PID 参数");
        return 1;
    };
    let Ok(mut target) = target_arg.parse::<u32>() else {
        diagnostics::log(&format!("watchdog: 目标 PID 非法：{target_arg}"));
        return 1;
    };
    diagnostics::log(&format!("watchdog: 启动，监控目标 pid={target}"));
    // 守护绑定启动时的诊断目录：运行中用户改了目录，本守护安静结束，
    // 下次启动由新主进程按新目录派生新守护，避免状态文件错位导致误拉起。
    let startup_dir = diagnostics::diagnostics_dir().to_path_buf();

    let mut recent_restarts: Vec<Instant> = Vec::new();
    loop {
        std::thread::sleep(POLL_INTERVAL);
        // 每次轮询从磁盘重读配置，让用户关闭开关/日志或改目录后立即生效。
        let stop_reason = settings_stop_reason(&startup_dir);
        if let Some(reason) = stop_reason {
            diagnostics::log(&format!("watchdog: {reason}，守护结束"));
            return 0;
        }
        if is_process_alive(target) {
            continue;
        }
        // 目标已退出：正常退出时安静收尾。
        if diagnostics::is_last_session_clean() {
            diagnostics::log(&format!("watchdog: 目标 pid={target} 正常退出，守护结束"));
            return 0;
        }
        recent_restarts.retain(|at| at.elapsed() < RESTART_WINDOW);
        if recent_restarts.len() >= MAX_RESTARTS {
            diagnostics::log(&format!(
                "watchdog: {RESTART_WINDOW:?} 内已连续拉起 {} 次，停止自动恢复以免循环崩溃",
                recent_restarts.len()
            ));
            return 0;
        }
        diagnostics::log(&format!(
            "watchdog: 目标 pid={target} 异常终止，准备重新拉起"
        ));
        std::thread::sleep(RESTART_DELAY);
        // 等待期间用户可能已正常退出或关闭开关，拉起前再复核一次。
        if settings_stop_reason(&startup_dir).is_some() || diagnostics::is_last_session_clean() {
            diagnostics::log("watchdog: 复核后无需拉起，守护结束");
            return 0;
        }
        match launch_child() {
            Ok(child) => {
                recent_restarts.push(Instant::now());
                target = child.id();
                diagnostics::log(&format!(
                    "watchdog: 已重新拉起，新 pid={target}，窗口内重启 {} 次",
                    recent_restarts.len()
                ));
            }
            Err(error) => {
                diagnostics::log(&format!("watchdog: 重新拉起失败，守护结束：{error}"));
                return 0;
            }
        }
    }
}

/// 检查磁盘上的最新设置是否要求守护停止，返回可读原因。
///
/// 守护是独立进程，不能读主进程的缓存，必须每次 `load_fresh()`。
///
/// # 参数
/// - `startup_dir`: 守护启动时绑定的诊断目录。
fn settings_stop_reason(startup_dir: &Path) -> Option<&'static str> {
    let cfg = config::load_fresh();
    if !cfg.logging.enabled {
        return Some("用户已关闭诊断日志");
    }
    if !cfg.recovery.auto_restart {
        return Some("用户已关闭自动恢复");
    }
    if diagnostics::resolve_dir_path(&cfg.logging) != startup_dir {
        return Some("日志目录已变更");
    }
    None
}

/// 拉起新的主程序实例（标记为由守护派生，避免嵌套守护）。
fn launch_child() -> std::io::Result<std::process::Child> {
    let exe = env::current_exe()?;
    let mut command = Command::new(exe);
    command.env(CHILD_ENV, "1");
    apply_hidden_flags(&mut command);
    command.spawn()
}

/// 给后台子进程补平台隐藏标志，避免无谓的控制台窗口。
fn apply_hidden_flags(command: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = command;
    }
}

/// 判断目标进程是否仍然存活（跨平台，零新增依赖）。
fn is_process_alive(pid: u32) -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::{
            Foundation::{CloseHandle, WAIT_TIMEOUT},
            System::Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject,
            },
        };
        // 查询受限权限足够 WaitForSingleObject 判断退出状态，失败即视为进程已不存在。
        let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            return false;
        };
        let alive = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
        unsafe {
            let _ = CloseHandle(handle);
        }
        alive
    }
    #[cfg(not(target_os = "windows"))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}
