//! 诊断与进程可靠性模块：统一运行日志、panic 崩溃留痕、会话状态与启动失败可见化。
//!
//! Rupix 在 release 下是 `windows_subsystem = "windows"` 无控制台程序，
//! 一旦启动失败或运行期 panic，stderr 输出无人接收，表现为「进程直接消失」。
//! 本模块把关键节点与崩溃回溯落盘到可配置的滚动日志（默认系统应用数据目录，
//! 可在设置页自定义目录或关闭），并用会话状态文件区分「正常退出」与「异常终止」：
//!
//! - 每次启动写 `running:<pid>:<时间>`；正常退出覆写为 `clean:<原因>`；
//! - 下次启动若仍读到 `running:`，说明上次未正常结束，可据此弹通知提示用户；
//! - 守护进程（见 [`crate::watchdog`]）也读同一状态文件决定是否自动拉起；
//! - 关闭日志后不再写盘、不保留会话状态，异常提醒与自动恢复同步停用。

use std::{
    env, fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use crate::config;

/// 诊断日志文件名。
const LOG_FILE: &str = "rupix-diagnostics.log";
/// 会话状态文件名（记录上次运行是正常结束还是异常中断）。
const SESSION_FILE: &str = "rupix-session.state";
/// 目录可写性探针文件名。
const PROBE_FILE: &str = ".rupix-diag-probe";
/// 日志滚动阈值：超过该体积时仅保留尾部，避免长期常驻无限增长。
const LOG_MAX_BYTES: u64 = 512 * 1024;
/// 滚动后保留的尾部体积（约一半，兼顾取证与体积）。
const LOG_KEEP_BYTES: usize = 256 * 1024;

/// 诊断目录（首次求值时确定，整个进程期不变；换目录需重启生效）。
static DIR: OnceLock<PathBuf> = OnceLock::new();
/// 诊断日志完整路径（缓存，便于返回 `'static` 引用）。
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
/// 诊断开关（设置页实时切换，立即生效）。
static ENABLED: AtomicBool = AtomicBool::new(true);

/// 诊断开关当前是否开启。
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// 实时切换诊断开关（设置页调用；关闭时顺带清理旧会话标记）。
///
/// # 参数
/// - `on`: `true` 开启，`false` 关闭。
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
    if on {
        // 关闭期间可能尚未创建目录，重新开启时先确保目录可写。
        let _ = fs::create_dir_all(diagnostics_dir());
        log("诊断日志已开启");
    } else {
        // 清掉遗留的 running 标记，避免日后重新开启时误报「上次异常退出」。
        let _ = fs::remove_file(session_state_path());
    }
}

/// 取诊断目录：按配置解析，日志开启时保证目录可写，不可写则回退系统默认目录。
///
/// 目录在进程启动时确定一次；设置页改目录提示「下次启动生效」，
/// 避免守护进程与主进程在同一运行期内看到两个不同的状态文件。
pub fn diagnostics_dir() -> &'static Path {
    DIR.get_or_init(|| pick_diagnostics_dir(&config::load().logging))
}

/// 诊断日志完整路径（设置页与提示文案展示给用户）。
pub fn log_path() -> &'static Path {
    LOG_PATH.get_or_init(|| diagnostics_dir().join(LOG_FILE))
}

/// 指定目录中的日志文件路径（设置页预览「下次启动生效」的路径用）。
///
/// # 参数
/// - `dir`: 目标诊断目录。
pub fn log_path_in(dir: &Path) -> PathBuf {
    dir.join(LOG_FILE)
}

/// 系统默认日志文件的展示路径（设置页点「恢复默认」后预览用）。
pub fn default_log_path_display() -> String {
    log_path_in(&default_dir_path()).display().to_string()
}

/// 会话状态文件完整路径。
pub fn session_state_path() -> PathBuf {
    diagnostics_dir().join(SESSION_FILE)
}

/// 系统默认诊断目录：放应用数据目录而非 exe 旁，避免安装目录只读或卸载时被误删。
///
/// 依次取 Windows `LOCALAPPDATA/Rupix`、macOS `Application Support/Rupix`、
/// Linux `XDG_STATE_HOME/rupix`（或 `~/.local/state/rupix`），
/// 最后兜底系统临时目录 `rupix-diagnostics`。
pub fn default_diagnostics_dir() -> PathBuf {
    let candidate = default_dir_path();
    if is_writable_dir(&candidate) {
        candidate
    } else {
        env::temp_dir().join("rupix-diagnostics")
    }
}

/// 按配置计算逻辑诊断目录（纯路径计算，不创建目录、不写盘）。
///
/// 自定义目录支持 `~` 展开；相对路径相对程序目录解析，沿用绿色便携习惯。
///
/// # 参数
/// - `logging`: 日志配置。
pub fn resolve_dir_path(logging: &config::LoggingConfig) -> PathBuf {
    let Some(raw) = logging.dir.as_deref() else {
        return default_dir_path();
    };
    expand_custom_dir(raw)
}

/// 系统默认目录的纯路径计算（不做可写性探测，便于设置页与单测使用）。
fn default_dir_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|dir| dir.join("Rupix"));
    #[cfg(target_os = "macos")]
    let base = env::var_os("HOME")
        .map(PathBuf::from)
        .map(|dir| dir.join("Library/Application Support/Rupix"));
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .map(|dir| dir.join("rupix"));
    base.unwrap_or_else(|| env::temp_dir().join("rupix-diagnostics"))
}

/// 展开自定义目录：`~` 指向用户主目录，相对路径相对程序目录。
fn expand_custom_dir(raw: &Path) -> PathBuf {
    let Some(text) = raw.to_str() else {
        return raw.to_path_buf();
    };
    if text == "~" || text.starts_with("~/") || text.starts_with("~\\") {
        let home = env::var_os("USERPROFILE")
            .or_else(|| env::var_os("HOME"))
            .map(PathBuf::from);
        if let Some(home) = home {
            let rest = &text[1..].trim_start_matches(['/', '\\']);
            return if rest.is_empty() {
                home
            } else {
                home.join(rest)
            };
        }
    }
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        config::config_dir().join(raw)
    }
}

/// 检查目录是否可写：创建目录 + 写删探针文件（对权限不足的磁盘提前兜底）。
///
/// # 参数
/// - `dir`: 待检查的目录路径。
pub fn is_writable_dir(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(PROBE_FILE);
    let ok = fs::write(&probe, b"").is_ok();
    let _ = fs::remove_file(&probe);
    ok
}

/// 启动时选定诊断目录：日志关闭时仅计算逻辑路径，开启时校验可写性并回退。
fn pick_diagnostics_dir(logging: &config::LoggingConfig) -> PathBuf {
    if !logging.enabled {
        // 用户明确关闭日志，不创建任何目录或文件。
        return resolve_dir_path(logging);
    }
    if logging.dir.is_some() {
        let custom = resolve_dir_path(logging);
        if is_writable_dir(&custom) {
            return custom;
        }
    }
    default_diagnostics_dir()
}

/// 用系统文件管理器打开当前诊断日志所在目录（设置页「打开日志文件夹」）。
pub fn open_log_folder() {
    let dir = diagnostics_dir();
    #[cfg(target_os = "windows")]
    let result = Command::new("explorer").arg(dir).spawn();
    #[cfg(target_os = "macos")]
    let result = Command::new("open").arg(dir).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let result = Command::new("xdg-open").arg(dir).spawn();
    if let Err(error) = result {
        log(&format!("打开日志目录失败：{error}"));
    }
}

/// 初始化进程级诊断：安装 panic hook、按配置确定目录并记录进程启动。
///
/// 必须在 `main` 最早期调用一次；守护进程与 CLI 也会走这里，
/// 但**不**改写 GUI 会话状态文件，避免污染主程序的异常退出判定。
pub fn init() {
    let logging = config::load().logging;
    ENABLED.store(logging.enabled, Ordering::Relaxed);
    let _ = DIR.set(pick_diagnostics_dir(&logging));
    let _ = LOG_PATH.set(diagnostics_dir().join(LOG_FILE));
    install_panic_hook();
    log(&format!(
        "=== PROCESS START v{} pid={} enabled={} dir={} ===",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        enabled(),
        diagnostics_dir().display()
    ));
}

/// 标记主 GUI 会话开始：判定上次是否异常终止并写入 `running:` 状态。
///
/// 只在成功拿到主程序单实例锁后调用，这样重复启动的第二个实例不会污染状态；
/// 日志关闭时直接返回 `false`，不写状态也不弹异常提醒。
///
/// # 返回
/// 上次会话是否非正常终止（首次运行或日志关闭返回 `false`）。
pub fn begin_gui_session() -> bool {
    if !enabled() {
        return false;
    }
    let abnormal = read_last_session_abnormal();
    mark_session_running();
    log(&format!(
        "=== GUI SESSION START pid={} previous_abnormal={abnormal} ===",
        std::process::id()
    ));
    abnormal
}

/// 读取当前会话状态文件是否标记为「正常退出」（守护进程轮询用）。
///
/// 主进程正常退出时 [`mark_clean_exit`] 会覆写状态文件；未覆写即视为异常终止。
/// 日志已关闭时返回 `true`，让仍在收尾的守护安静退出。
pub fn is_last_session_clean() -> bool {
    if !enabled() {
        return true;
    }
    fs::read_to_string(session_state_path())
        .map(|text| text.trim().starts_with("clean:"))
        .unwrap_or(false)
}

/// 追加一行诊断日志（格式：`[时间 pid=...] 消息`）。
///
/// 日志关闭或写盘失败直接忽略：诊断不能反过来影响业务。
///
/// # 参数
/// - `msg`: 日志正文（单行或多行均可）。
pub fn log(msg: &str) {
    if !enabled() {
        return;
    }
    let line = format!("[{} pid={}] {msg}\n", now_stamp(), std::process::id());
    let path = log_path();
    // 体积超限先滚动，再追加，保证长期常驻不会撑爆磁盘。
    if let Ok(meta) = fs::metadata(path)
        && meta.len() > LOG_MAX_BYTES
    {
        roll_log(path);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// 写入「正常退出」会话标记，供守护与下次启动判断。
///
/// # 参数
/// - `reason`: 退出原因短标识（如 `tray_quit` / `start_failed`），写入状态文件与日志。
pub fn mark_clean_exit(reason: &str) {
    if !enabled() {
        return;
    }
    let _ = fs::write(session_state_path(), format!("clean:{reason}\n"));
    log(&format!("=== SESSION END reason={reason} ==="));
}

/// 把当前会话标记为运行中（ panic / 被强杀时不会改写，从而留下异常证据）。
fn mark_session_running() {
    let stamp = now_epoch_millis();
    let _ = fs::write(
        session_state_path(),
        format!("running:{}:{stamp}\n", std::process::id()),
    );
}

/// 读取上次会话状态：文件不存在视为首次运行；`running:` 开头视为异常终止。
fn read_last_session_abnormal() -> bool {
    let Ok(text) = fs::read_to_string(session_state_path()) else {
        return false;
    };
    let trimmed = text.trim();
    trimmed.starts_with("running:") || (!trimmed.is_empty() && !trimmed.starts_with("clean:"))
}

/// 安装 panic hook：把负载、位置与强制回溯写进统一日志，并链式调用原 hook。
///
/// 不在 hook 内弹窗或操作 UI：崩溃线程状态不可控，弹窗可能阻塞或二次崩溃，
/// 可见提示交给下次启动的异常退出通知完成。
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(text) = info.payload().downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            text.clone()
        } else {
            "（非文本负载）".to_string()
        };
        let location = info
            .location()
            .map(|loc| loc.to_string())
            .unwrap_or_else(|| "未知位置".to_string());
        let backtrace = std::backtrace::Backtrace::force_capture();
        log(&format!(
            "!!! PANIC pid={} location={location} payload={payload}\n{backtrace}",
            std::process::id()
        ));
        previous(info);
    }));
}

/// 启动阶段的致命错误可见化：记日志 + Windows 原生错误弹窗。
///
/// 仅用于主窗口 / 主视图创建失败等「马上要退出」的场景，
/// 让无控制台的 release 用户直接看到原因与日志位置，而不是静默消失。
///
/// # 参数
/// - `title`: 弹窗标题。
/// - `body`: 面向用户的中文/英文错误说明（一般已包含日志路径）。
pub fn show_fatal_error(title: &str, body: &str) {
    log(&format!("启动失败：{title} — {body}"));
    #[cfg(target_os = "windows")]
    message_box(title, body);
    #[cfg(not(target_os = "windows"))]
    {
        eprintln!("{title}: {body}");
    }
}

/// Windows 原生错误弹窗（复用已有 `windows` 依赖，不依赖 rgpui 事件循环）。
#[cfg(target_os = "windows")]
fn message_box(title: &str, body: &str) {
    use windows::{
        Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW},
        core::PCWSTR,
    };
    // Win32 需要 NUL 结尾的 UTF-16；两个 Vec 在调用期间保持存活。
    let title_wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let body_wide: Vec<u16> = body.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: 两个 PCWSTR 均指向本函数内有效且 NUL 结尾的 UTF-16 缓冲区；hwnd 为 None 表示无属主窗口。
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR::from_raw(body_wide.as_ptr()),
            PCWSTR::from_raw(title_wide.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// 日志滚动：保留尾部 [`LOG_KEEP_BYTES`] 字节，丢弃较早内容。
fn roll_log(path: &Path) {
    let Ok(bytes) = fs::read(path) else {
        return;
    };
    if bytes.len() <= LOG_KEEP_BYTES {
        return;
    }
    let tail = &bytes[bytes.len() - LOG_KEEP_BYTES..];
    // 从下一个完整行开始保留，避免留下半行日志难以阅读。
    let start = tail.iter().position(|&b| b == b'\n').unwrap_or(0) + 1;
    let _ = fs::write(path, &tail[start..]);
}

/// 人类可读的本地时间（秒 + 毫秒，UTC 即可满足排障时序）。
fn now_stamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
        now.subsec_millis()
    )
}

/// Unix 毫秒时间戳（会话状态记录用）。
fn now_epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// 日志路径格式化（弹窗与通知文案拼装用）。
pub fn log_path_display() -> String {
    log_path().display().to_string()
}

#[cfg(test)]
mod tests {
    //! 诊断路径解析单测（纯路径计算，不依赖真实目录是否存在）。

    use super::*;

    /// 缺省目录落在系统应用数据目录下，而不是 exe 旁边。
    #[test]
    fn default_dir_is_not_exe_dir() {
        let cfg = config::LoggingConfig::default();
        let dir = resolve_dir_path(&cfg);
        assert!(!dir.starts_with(config::config_dir()));
        assert!(dir.file_name().is_some());
    }

    /// 自定义绝对路径原样使用，相对路径相对程序目录解析。
    #[test]
    fn custom_dir_resolution() {
        let abs = PathBuf::from(if cfg!(windows) {
            "D:/rupix-logs"
        } else {
            "/tmp/rupix-logs"
        });
        let cfg = config::LoggingConfig {
            enabled: true,
            dir: Some(abs.clone()),
        };
        assert_eq!(resolve_dir_path(&cfg), abs);
        assert_eq!(log_path_in(&abs), abs.join(LOG_FILE));

        let rel = config::LoggingConfig {
            enabled: false,
            dir: Some(PathBuf::from("logs")),
        };
        assert_eq!(resolve_dir_path(&rel), config::config_dir().join("logs"));
    }
}
