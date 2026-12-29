//! OCR 模块：基于 rusto-rs（PP-OCRv6 tiny + 纯 Rust 推理后端）的离线中英文及小语种识别。
//!
//! 三处来源（按优先级）：
//! 1. 手动指定：设置页 OCR 模型中逐个指定检测 / 识别 / 字典三个文件，
//!    文件名不做任何匹配，换模型直接选文件即可。
//! 2. 默认目录：在 [`candidate_dirs`] 列出的目录里找模型三件套
//!    （[`KNOWN_TRIOS`] 列出的家族按名识别，表外走通用兜底）。
//! 3. 内嵌：`--features bundled-ocr-models` 把默认三件套打进二进制（约 +6.4MB），
//!    外置全缺时首次落盘到临时目录再交给引擎，开箱即用；默认关闭。
//!
//! 缺失时调用方只管提示用户模型不存在，不 panic。
//!
//! - 引擎全局懒加载一次，多线程共享（`ffi_bindgen::RustO` 内部用 Mutex 包装，是 `Send + Sync`）；
//! - [`recognize_image`] 是阻塞调用（单张大图约 0.5–1.5s），必须在后台线程跑，
//!   前台直接调会卡死界面（见 viewer 的识别按钮）；
//! - 结果先过 [`filter_lines`]（低置信度与图标误检过滤），坐标直接是图片像素，
//!   与 `shapes` 同一坐标系，可直接落成文字标注。

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use image::RgbaImage;
use rusto::ffi_bindgen::{
    DetectTextResult, DetectionConfig, InitializeConfig, OcrRunOptions, OutputGranularity,
    PostDetectionOptions, PreRecognitionOptions, RecognitionConfig, RustO,
};

use crate::{config, shapes::PixelRect};

/// 行保留阈值：spike 中正常行 89%+、误检 50–62%，取 0.65 留余量。
pub const MIN_LINE_CONFIDENCE: f32 = 0.65;
/// 单字行保留阈值：spike 里壁纸曲线曾检出 83% 的单个 `0`，单字误检常见，门槛从严。
pub const MIN_SINGLE_CHAR_CONFIDENCE: f32 = 0.9;
/// 落为标注时字号下限（图片像素）：框高过小多半是误检残留或装饰字，不放大展示。
pub const OCR_TEXT_SIZE_MIN: f32 = 12.0;
/// 落为标注时字号上限（图片像素）：整行大标题也钳制，避免一落盘就糊满屏。
pub const OCR_TEXT_SIZE_MAX: f32 = 96.0;
/// 默认模型文件名：检测模型（内嵌包与自动查找首选，见 [`KNOWN_TRIOS`] 首项）。
const DET_MODEL: &str = "ppocrv6_tiny_det.rten";
/// 默认模型文件名：识别模型（同上）。
const REC_MODEL: &str = "ppocrv6_tiny_rec.rten";
/// 默认模型文件名：字符字典（同上）。
const KEYS_FILE: &str = "ppocrv6_dict.txt";
/// 环境变量覆盖模型目录（开发期切换模型版本用）。
const MODELS_ENV: &str = "RUPIX_OCR_MODELS";
/// 上游模型库地址（rusto 官方模型仓库，设置页下载指引展示用）。
pub const MODELS_UPSTREAM_URL: &str =
    "https://huggingface.co/byrizki/rusto-models/tree/main/ppocrv6-tiny";
/// 国内镜像模型库地址（hf-mirror，国内访问通常比 huggingface.co 稳）。
pub const HF_MODELS_URL: &str = "https://hf-mirror.com/byrizki/rusto-models/tree/main/ppocrv6-tiny";
/// 一键下载命令（仓库根下执行，设置页下载指引展示 / 复制用）。
pub const DOWNLOAD_CMD: &str =
    "powershell -ExecutionPolicy Bypass -File scripts/download-ocr-models.ps1";

/// 已知模型三件套（检测 / 识别 / 字典文件名 + 家族标签），按优先级排序。
///
/// 首选 PP-OCRv6 tiny（默认，与内嵌包一致）；其余为 rusto 0.4 支持的家族，
/// 含小语种识别模型（与 PP-OCRv5 mobile 检测模型搭配）。
/// 用户从上游模型目录（见 `scripts/download-ocr-models.ps1`）下载任一套，
/// 在设置页指向该目录即可使用。文件名遵循 rusto-core `get_base_pipeline_assets` 的规范名。
const KNOWN_TRIOS: &[(&str, &str, &str, &str)] = &[
    (DET_MODEL, REC_MODEL, KEYS_FILE, "PP-OCRv6 tiny"),
    (
        "ppocrv6_tiny_int8_det.rten",
        "ppocrv6_tiny_int8_rec.rten",
        "ppocrv6_dict.txt",
        "PP-OCRv6 tiny int8",
    ),
    (
        "ppocrv6_tiny_fp16_det.mnn",
        "ppocrv6_tiny_fp16_rec.mnn",
        "ppocrv6_dict.txt",
        "PP-OCRv6 tiny fp16",
    ),
    (
        "ppocrv6_small_det.rten",
        "ppocrv6_small_rec.rten",
        "ppocrv6_small_dict.txt",
        "PP-OCRv6 small",
    ),
    (
        "ppocrv6_medium_det.rten",
        "ppocrv6_medium_rec.rten",
        "ppocrv6_medium_dict.txt",
        "PP-OCRv6 medium",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_mobile_rec.rten",
        "ppocrv5_dict.txt",
        "PP-OCRv5 mobile",
    ),
    (
        "ppocrv4_mobile_det.rten",
        "ppocrv4_mobile_rec.rten",
        "ppocrv4_dict.txt",
        "PP-OCRv4 mobile",
    ),
    // 小语种：与 PP-OCRv5 mobile 检测模型搭配，识别模型与字典按语种区分。
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_arabic.rten",
        "ppocrv5_dict_arabic.txt",
        "PP-OCRv5 阿拉伯语",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_cyrillic.rten",
        "ppocrv5_dict_cyrillic.txt",
        "PP-OCRv5 西里尔语",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_devanagari.rten",
        "ppocrv5_dict_devanagari.txt",
        "PP-OCRv5 天城文",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_el.rten",
        "ppocrv5_dict_el.txt",
        "PP-OCRv5 希腊语",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_eslav.rten",
        "ppocrv5_dict_eslav.txt",
        "PP-OCRv5 东斯拉夫语",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_korean.rten",
        "ppocrv5_dict_korean.txt",
        "PP-OCRv5 韩语",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_latin.rten",
        "ppocrv5_dict_latin.txt",
        "PP-OCRv5 拉丁语",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_ta.rten",
        "ppocrv5_dict_ta.txt",
        "PP-OCRv5 泰米尔语",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_te.rten",
        "ppocrv5_dict_te.txt",
        "PP-OCRv5 泰卢固语",
    ),
    (
        "ppocrv5_mobile_det.rten",
        "ppocrv5_rec_th.rten",
        "ppocrv5_dict_th.txt",
        "PP-OCRv5 泰语",
    ),
];

/// 解析出的可用模型：三个文件绝对路径 + 家族标签 + 所在目录。
struct ResolvedModels {
    /// 检测模型文件（绝对路径）。
    det: PathBuf,
    /// 识别模型文件（绝对路径）。
    rec: PathBuf,
    /// 字符字典文件（绝对路径）。
    keys: PathBuf,
    /// 家族标签（设置页展示用，如 `PP-OCRv6 tiny` / `自定义组合`）。
    label: String,
    /// 三件套所在目录（同时用作 rusto 的 `model_path` / `cache_dir`）。
    dir: PathBuf,
}

/// 内嵌模型落盘目录（外置模型缺失时的兜底位置，与 [`bundled_models`] 共用）。
/// 目录名与 rucap 区分，避免两程序互相覆盖。
#[cfg(feature = "bundled-ocr-models")]
fn bundled_models_dir() -> PathBuf {
    std::env::temp_dir().join("rupix-ocr-models")
}

/// 内嵌模型字节：仅 `bundled-ocr-models` 特性开启时编译。
///
/// 三件套已进仓库（`assets/ocr-models/`）；更新版本才需跑
/// `scripts/download-ocr-models.ps1`，缺文件时 `include_bytes!` 直接编译失败
/// （这是有意的：发版包不允许静默缺模型）。
#[cfg(feature = "bundled-ocr-models")]
const BUNDLED_DET_MODEL: &[u8] = include_bytes!("../assets/ocr-models/ppocrv6_tiny_det.rten");
/// 内嵌模型字节：识别模型（见 [`BUNDLED_DET_MODEL`] 的下载说明）。
#[cfg(feature = "bundled-ocr-models")]
const BUNDLED_REC_MODEL: &[u8] = include_bytes!("../assets/ocr-models/ppocrv6_tiny_rec.rten");
/// 内嵌模型字节：字符字典（见 [`BUNDLED_DET_MODEL`] 的下载说明）。
#[cfg(feature = "bundled-ocr-models")]
const BUNDLED_KEYS_FILE: &[u8] = include_bytes!("../assets/ocr-models/ppocrv6_dict.txt");

/// OCR 识别出的一行：文本 + 置信度 + 图片像素坐标框（可直接落成 `Shape::Text`）。
#[derive(Clone, Debug)]
pub struct OcrLine {
    /// 行文本（已 trim）。
    pub text: String,
    /// 行置信度（0–1）。
    pub confidence: f32,
    /// 行外包矩形（图片像素坐标，与底图同尺寸）。
    pub rect: PixelRect,
}

/// 外置模型候选目录（按优先级排序；手动指定的三个文件另走 [`custom_model_files`]，优先级更高）：
/// 1. `RUPIX_OCR_MODELS` 环境变量（显式指定即尊重，即使目录缺失也排第一，方便报错指路）；
/// 2. exe 旁 `models/`（默认位置：构建脚本同步开发期模型到输出目录旁，
///    发版时随安装包把 `models` 目录放 exe 旁即可）；
/// 3. 当前工作目录下 `models/`（解压即用形态）；
/// 4. 包根下 `assets/ocr-models/`（编译期绝对路径兜底：仓库内提交的默认模型）。
fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    // 1. 环境变量优先，方便开发期切换模型版本；缺失也保留用于报错指路。
    if let Some(dir) = std::env::var_os(MODELS_ENV).map(PathBuf::from) {
        dirs.push(dir);
    }
    // 2. 发版形态：模型随安装包放在 exe 旁的 models 目录。
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        dirs.push(parent.join("models"));
    }
    // 3. 当前工作目录下的解压即用布局。
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("models"));
    }
    // 4. 包根兜底（仅调试构建）：仓库内提交的默认模型，方便 `cargo run` 开箱即用；
    // 发版不带编译期固定路径，二进制拷到哪都不回头找本机包根。
    #[cfg(debug_assertions)]
    dirs.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/ocr-models"));
    // 去重（exe 目录恰好等于 cwd 等情况），保持优先级顺序。
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

/// 设置页手动指定的三件套文件（检测 / 识别 / 字典各一，存统一配置）。
///
/// 三项都可用才生效；任一项缺失或文件被删即视为未指定，回退自动查找。
/// 文件名不做任何匹配，叫什么都能用。
pub fn custom_model_files() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let files = config::load().ocr;
    // 配置路径可能已被用户删除：逐项校验存在性，任一项失效即整体回退。
    let usable = |path: Option<&PathBuf>| path.filter(|path| path.is_file()).cloned();
    Some((
        usable(files.det.as_ref())?,
        usable(files.rec.as_ref())?,
        usable(files.keys.as_ref())?,
    ))
}

/// 持久化手动指定的三件套文件（None 表示该项未设置，写入失败仅忽略）。
///
/// 保存后立即失效已缓存的引擎，使新模型在当前进程内直接生效、无需重启。
pub fn store_custom_model_files(det: Option<&Path>, rec: Option<&Path>, keys: Option<&Path>) {
    config::update(|cfg| {
        cfg.ocr.det = det.map(Path::to_path_buf);
        cfg.ocr.rec = rec.map(Path::to_path_buf);
        cfg.ocr.keys = keys.map(Path::to_path_buf);
    });
    invalidate_engine();
}

/// 清除手动指定的三件套，恢复自动查找。
///
/// 与 [`store_custom_model_files`] 一样失效引擎缓存，让恢复后的模型立即生效。
pub fn clear_custom_model_files() {
    config::update(|cfg| {
        cfg.ocr.det = None;
        cfg.ocr.rec = None;
        cfg.ocr.keys = None;
    });
    invalidate_engine();
}

/// 文件可用（存在且非空）：设置页选文件时过滤占位空文件用。
pub fn is_usable_file(path: &Path) -> bool {
    // 元数据读不到按不可用处理。
    path.is_file() && path.metadata().map(|meta| meta.len() > 0).unwrap_or(false)
}

/// 在指定目录里找一套完整三件套：先按 [`KNOWN_TRIOS`] 匹配已知家族，
/// 名字不在表里的走通用兜底（检测 / 识别 / 字典各恰好一个即认，
/// 多个并存时视为歧义而不认，避免用错模型）。
fn find_trio(dir: &Path) -> Option<ResolvedModels> {
    // 已知家族按表内优先级匹配。
    for (det, rec, keys, label) in KNOWN_TRIOS {
        let (det, rec, keys) = (dir.join(det), dir.join(rec), dir.join(keys));
        if det.is_file() && rec.is_file() && keys.is_file() {
            return Some(ResolvedModels {
                det,
                rec,
                keys,
                label: label.to_string(),
                dir: dir.to_path_buf(),
            });
        }
    }
    // 通用兜底：文件名含 det / rec 的 .rten 或 .mnn 各一个，加含 dict / key 的一个 .txt。
    // 大小写不敏感（上游偶有大小写差异）；数量不是恰好各一就不认。
    let entries = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .collect::<Vec<_>>();
    let mut dets = Vec::new();
    let mut recs = Vec::new();
    let mut keys = Vec::new();
    for entry in &entries {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        // 非 UTF-8 文件名按空串处理，自然落选，不中断遍历。
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if (name.ends_with(".rten") || name.ends_with(".mnn")) && name.contains("det") {
            dets.push(path);
        } else if (name.ends_with(".rten") || name.ends_with(".mnn")) && name.contains("rec") {
            recs.push(path);
        } else if name.ends_with(".txt") && (name.contains("dict") || name.contains("key")) {
            keys.push(path);
        }
    }
    // 用模式匹配直接取出唯一元素：数量不是恰好各一则整体不认，不需要 unwrap。
    // 注意绑定的名字不能叫 keys：会把守卫里的 keys（待判空向量）遮蔽成 PathBuf。
    match (dets.pop(), recs.pop(), keys.pop()) {
        (Some(det), Some(rec), Some(key_file))
            if dets.is_empty() && recs.is_empty() && keys.is_empty() =>
        {
            Some(ResolvedModels {
                det,
                rec,
                keys: key_file,
                label: "自定义组合".to_string(),
                dir: dir.to_path_buf(),
            })
        }
        _ => None,
    }
}

/// 在候选位置找第一套可用的外置模型（文件 + 家族，无则返回 `None`）。
///
/// 手动指定的三个文件优先（文件名不做匹配，换模型不用搬文件），
/// 其次按目录优先级自动发现。
fn resolve_external() -> Option<ResolvedModels> {
    // 手动指定优先：三文件齐全即用，标签固定便于设置页展示。
    if let Some((det, rec, keys)) = custom_model_files() {
        return Some(ResolvedModels {
            dir: det
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
            det,
            rec,
            keys,
            label: "手动指定".to_string(),
        });
    }
    candidate_dirs()
        .into_iter()
        .filter(|dir| dir.is_dir())
        .find_map(|dir| find_trio(&dir))
}

/// 当前实际生效的模型标签：设置页展示用，无则返回 `None`。
///
/// 外置优先（与 [`engine`] 一致）；外置全缺且开启内嵌特性时返回内嵌缓存信息，
/// 避免内嵌版部署到用户机器后设置页误报「模型缺失」。
pub fn active_models_info() -> Option<(String, PathBuf)> {
    if let Some(resolved) = resolve_external() {
        return Some((resolved.label, resolved.dir));
    }
    #[cfg(feature = "bundled-ocr-models")]
    {
        Some(("PP-OCRv6 tiny（内嵌）".to_string(), bundled_models_dir()))
    }
    #[cfg(not(feature = "bundled-ocr-models"))]
    {
        None
    }
}

/// 设置页展示的三文件（检测 / 识别 / 字典各一，缺位为 `None`）。
///
/// 手动指定齐全就用它；否则用当前生效三件套的对应文件；
/// 无生效模型就全空——默认文件夹本身不展示，只展示文件。
pub fn effective_model_files() -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>) {
    // 手动指定优先：三文件齐全即整套采用。
    if let Some((det, rec, keys)) = custom_model_files() {
        return (Some(det), Some(rec), Some(keys));
    }
    // 其次用当前生效三件套（默认目录自动发现的结果）。
    if let Some(resolved) = resolve_external() {
        return (Some(resolved.det), Some(resolved.rec), Some(resolved.keys));
    }
    (None, None, None)
}

/// 是否内嵌构建（设置页展示用：无外置时也可用，不算缺模型）。
pub fn is_bundled() -> bool {
    cfg!(feature = "bundled-ocr-models")
}

/// 模型是否可用：内嵌特性开启时恒为真（内存字节兜底），否则看外置三件套。
pub fn models_available() -> bool {
    // 内嵌包自带模型，开箱即用，不再报“模型未找到”。
    if cfg!(feature = "bundled-ocr-models") {
        return true;
    }
    resolve_external().is_some()
}

/// 全局 OCR 引擎：懒加载并常驻复用；切换模型时经 [`invalidate_engine`] 失效重建。
static ENGINE: RwLock<Option<Arc<RustO>>> = RwLock::new(None);

/// 失效已缓存的 OCR 引擎，使下一次识别按当前模型重新加载（无需重启程序）。
///
/// 仅清空缓存；正在进行的识别仍持有旧 `Arc` 直到结束，不会被中途打断。
pub fn invalidate_engine() {
    let mut guard = ENGINE.write().unwrap_or_else(|error| error.into_inner());
    *guard = None;
}

/// 用三件套构造 rusto 初始化配置。
///
/// 显式给出检测 / 识别 / 字典三个文件绝对路径，使引擎完全离线加载：
/// 即使目录里是自定义文件名或手动指定的小语种模型，也不会退回缓存目录或触发联网下载。
fn init_config(models: &ResolvedModels) -> InitializeConfig {
    let dir = models.dir.to_string_lossy().into_owned();
    InitializeConfig {
        model_path: Some(dir.clone()),
        cache_dir: Some(dir),
        detection: Some(DetectionConfig {
            model_path: Some(models.det.to_string_lossy().into_owned()),
            ..Default::default()
        }),
        recognition: Some(RecognitionConfig {
            model_path: Some(models.rec.to_string_lossy().into_owned()),
            dict_path: Some(models.keys.to_string_lossy().into_owned()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// 内嵌模型落盘：rusto 只从文件加载权重，故把 `include_bytes!` 写到临时目录再交给引擎。
///
/// 缓存内容与内嵌字节完全一致时跳过写入，避免每次启动重复写 6MB；
/// 内容过期或损坏时先写带进程号的临时文件再原子替换，防止多进程同时启动留下半截文件。
#[cfg(feature = "bundled-ocr-models")]
fn bundled_models() -> anyhow::Result<ResolvedModels> {
    let dir = bundled_models_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|error| anyhow::anyhow!("创建 OCR 内置模型缓存目录失败：{error}"))?;
    let files: [(&str, &[u8]); 3] = [
        (DET_MODEL, BUNDLED_DET_MODEL),
        (REC_MODEL, BUNDLED_REC_MODEL),
        (KEYS_FILE, BUNDLED_KEYS_FILE),
    ];
    for (name, bytes) in files {
        let path = dir.join(name);
        // 比对完整内容而不只是长度：长度碰巧相同但缓存损坏时也能自愈。
        let fresh = std::fs::read(&path)
            .map(|data| data == bytes)
            .unwrap_or(false);
        if fresh {
            continue;
        }
        let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, bytes)
            .map_err(|error| anyhow::anyhow!("释放 OCR 内置模型失败：{error}"))?;
        // Windows 的 rename 不能覆盖已存在目标，先删旧文件再原子改名。
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        if let Err(error) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow::anyhow!("替换 OCR 内置模型缓存失败：{error}"));
        }
    }
    Ok(ResolvedModels {
        det: dir.join(DET_MODEL),
        rec: dir.join(REC_MODEL),
        keys: dir.join(KEYS_FILE),
        label: "PP-OCRv6 tiny（内嵌）".to_string(),
        dir,
    })
}

/// 获取全局引擎（首次初始化；模型缺失 / 加载失败返回错误，且失败不缓存，下次可重试）。
fn engine() -> anyhow::Result<Arc<RustO>> {
    // 读锁命中直接克隆 Arc 返回，释放锁后再做识别，不阻塞模型切换。
    if let Some(engine) = ENGINE
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
    {
        return Ok(Arc::clone(engine));
    }
    // 手动指定三文件 / 默认目录自动发现优先；全缺时走内嵌字节（仅 bundled 特性编译）。
    let models = match resolve_external() {
        Some(resolved) => resolved,
        None => {
            #[cfg(feature = "bundled-ocr-models")]
            {
                bundled_models()?
            }
            #[cfg(not(feature = "bundled-ocr-models"))]
            {
                let tried: Vec<String> = candidate_dirs()
                    .iter()
                    .map(|dir| dir.display().to_string())
                    .collect();
                anyhow::bail!(
                    "未找到 OCR 模型（已查找：{}）。请在设置 → OCR 模型中指定三个模型文件，或用 RUPIX_OCR_MODELS 环境变量指定目录",
                    tried.join("；")
                );
            }
        }
    };
    // 注册纯 Rust 推理后端（rten），再构造引擎；写锁竞败（多线程同时点识别）时复用胜者实例。
    // RustO::initialize 本身返回 Arc<Self>（内部已用 Mutex 包装会话）。
    rusto::init();
    let fresh = RustO::initialize(init_config(&models))
        .map_err(|error| anyhow::anyhow!("OCR 引擎加载失败（{}）：{error}", models.label))?;
    let mut guard = ENGINE.write().unwrap_or_else(|error| error.into_inner());
    if let Some(engine) = guard.as_ref() {
        return Ok(Arc::clone(engine));
    }
    *guard = Some(Arc::clone(&fresh));
    Ok(fresh)
}

/// 构造识别选项：收紧检测框外扩与同行字距，避免 UI 相邻小按钮被合并成一行。
///
/// 13 张测试图实测：默认参数（unclip 2.0 / det_thresh 0.3 / word_x 0.4）会把
/// 「编辑 视图工具」等相邻按钮并成一行；收紧后合成图 CER 仍为 0，
/// UI 菜单独立成行命中数 4 → 17，平均框高 30.4 → 22.6，耗时约 +6~11%。
fn run_options() -> OcrRunOptions {
    OcrRunOptions {
        output: OutputGranularity::Lines,
        post_detection: Some(PostDetectionOptions {
            unclip_ratio: Some(1.2),
            threshold: Some(0.40),
            ..Default::default()
        }),
        pre_recognition: Some(PreRecognitionOptions {
            word_x_threshold: Some(0.15),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// 识别整张底图并过滤，返回可直接展示 / 落标注的行。
///
/// # 注意
/// 阻塞调用（单张大图约 0.5–1.5s），必须在后台线程执行，禁止在 UI 线程直接调用。
pub fn recognize_image(img: &RgbaImage) -> anyhow::Result<Vec<OcrLine>> {
    let engine = engine()?;
    let (width, height) = (img.width(), img.height());
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    // rusto 的 RGB 接口吃 24-bit 交错像素；把 RGBA 去掉 alpha。
    let stride = width as usize * 3;
    let mut rgb = Vec::with_capacity(stride * height as usize);
    for pixel in img.as_raw().as_chunks::<4>().0 {
        rgb.push(pixel[0]);
        rgb.push(pixel[1]);
        rgb.push(pixel[2]);
    }
    let result = engine
        .detect_text_rgb(rgb, width, height, stride as u64, run_options())
        .map_err(|error| anyhow::anyhow!("OCR 识别失败：{error}"))?;
    let lines = match result {
        DetectTextResult::Structured { results } => results
            .into_iter()
            .map(|item| {
                let frame = item.frame;
                OcrLine {
                    text: item.text.trim().to_string(),
                    confidence: item.score,
                    rect: PixelRect::new(
                        frame.left.max(0.0),
                        frame.top.max(0.0),
                        frame.width,
                        frame.height,
                    ),
                }
            })
            .collect(),
        // Lines 粒度下不会返回 Spatial；即便降级，也只取非空文本并给满置信度兜底。
        DetectTextResult::Spatial { text } => text
            .lines()
            .map(|line| OcrLine {
                text: line.trim().to_string(),
                confidence: 1.0,
                rect: PixelRect::new(0.0, 0.0, 0.0, 0.0),
            })
            .filter(|line| !line.text.is_empty())
            .collect(),
    };
    Ok(filter_lines(lines))
}

/// 过滤识别行：去空行、低置信度行、单字低置信行（图标 / 纹理误检多半落在这里）。
pub fn filter_lines(lines: Vec<OcrLine>) -> Vec<OcrLine> {
    lines
        .into_iter()
        .filter(|line| {
            // 空行（含纯空白）直接丢弃；这里再 trim 一次，不依赖上游是否洗过。
            if line.text.trim().is_empty() {
                return false;
            }
            // 单字行从严：壁纸曲线都能检出 83% 的单个 `0`。
            let threshold = if line.text.chars().count() <= 1 {
                MIN_SINGLE_CHAR_CONFIDENCE
            } else {
                MIN_LINE_CONFIDENCE
            };
            line.confidence >= threshold
        })
        .collect()
}

/// 行框高换算标注字号（图片像素，钳制到展示区间）。
pub fn line_text_size(rect_h: f32) -> f32 {
    rect_h.clamp(OCR_TEXT_SIZE_MIN, OCR_TEXT_SIZE_MAX)
}

/// 按检测框宽度拟合字号（照片式 overlay 原位对齐用）：先以框高试排量出宽度，
/// 再等比缩到框宽，**只降不升**（上限框高）。
///
/// 之前允许放大：窄行会被撑到两倍高，盖住下一行。实测框高本身已接近字号，
/// 封顶后各行尺寸基本一致，宽行只缩小不放大，行间不再打架；
/// 剩下的宽度差左对齐留白，高度差由紧贴内容的底色块吃掉。
pub fn fit_text_size(measured_w: f32, box_w: f32, box_h: f32) -> f32 {
    if measured_w <= 0.0 || box_w <= 0.0 {
        return line_text_size(box_h);
    }
    line_text_size((box_h * box_w / measured_w).min(box_h))
}

/// 多行拼成复制文本（换行分隔，空集合返回空串）。
pub fn lines_text(lines: &[OcrLine]) -> String {
    lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    //! OCR 模块单测：过滤规则、字号换算与三件套识别（纯函数 / 空文件，不加载模型）。

    use super::*;

    /// 过滤：空行 / 低置信 / 单字低置信丢弃，正常行保留（阈值取自 spike 实测）。
    #[test]
    fn filter_lines_cases() {
        let line = |text: &str, confidence: f32| OcrLine {
            text: text.to_string(),
            confidence,
            rect: PixelRect::new(0.0, 0.0, 100.0, 20.0),
        };
        let out = filter_lines(vec![
            // 正常行保留。
            line("拾景", 0.95),
            line("托盘图标（正常）", 0.89),
            // 空行丢弃。
            line("   ", 0.99),
            // 低置信多字行丢弃。
            line("B~T|××", 0.62),
            // 单字 83% 照样丢弃（spike 里壁纸曲线的 `0`）。
            line("0", 0.83),
            // 单字高置信保留。
            line("C", 0.95),
        ]);
        let texts: Vec<_> = out.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["拾景", "托盘图标（正常）", "C"]);
    }

    /// 字号换算：框高直接当字号，过大过小钳制。
    #[test]
    fn line_text_size_cases() {
        assert_eq!(line_text_size(28.0), 28.0);
        assert_eq!(line_text_size(4.0), OCR_TEXT_SIZE_MIN);
        assert_eq!(line_text_size(200.0), OCR_TEXT_SIZE_MAX);
    }

    /// 宽度拟合：只降不升（上限框高），无效输入回退框高。
    #[test]
    fn fit_text_size_cases() {
        // 框高 20 试排宽 200，框宽只有 100 → 缩到 10，钳制到下限 12。
        assert_eq!(fit_text_size(200.0, 100.0, 20.0), OCR_TEXT_SIZE_MIN);
        // 试排宽 50，框宽 100：按宽可放到 40，但封顶框高 20，保持一致不遮挡。
        assert_eq!(fit_text_size(50.0, 100.0, 20.0), 20.0);
        // 试排与框同宽 → 正好框高。
        assert_eq!(fit_text_size(100.0, 100.0, 20.0), 20.0);
        // 量不到宽 / 框宽无效 → 回退框高。
        assert_eq!(fit_text_size(0.0, 100.0, 20.0), 20.0);
        assert_eq!(fit_text_size(50.0, 0.0, 20.0), 20.0);
    }

    /// 文本拼接：换行分隔，原样保留行内容。
    #[test]
    fn lines_text_cases() {
        let line = |text: &str| OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            rect: PixelRect::new(0.0, 0.0, 100.0, 20.0),
        };
        assert_eq!(lines_text(&[line("拾景"), line("Rupix")]), "拾景\nRupix");
        assert!(lines_text(&[]).is_empty());
    }

    /// 三件套识别：已知家族按名匹配，未知名字走通用兜底，缺件 / 歧义不认。
    ///
    /// 只建空文件（`find_trio` 仅判断存在性，不读模型内容，不触发推理）。
    #[test]
    fn find_trio_cases() {
        // 用例互不干扰：同一父目录下按用例分子目录，跑完整体删除。
        let root = std::env::temp_dir().join("rupix-ocr-trio-test");
        let _ = std::fs::remove_dir_all(&root);
        let touch = |dir: &std::path::Path, names: &[&str]| {
            std::fs::create_dir_all(dir).unwrap();
            for name in names {
                std::fs::write(dir.join(name), []).unwrap();
            }
        };
        // 已知家族：默认三件套命中首项。
        let known = root.join("known");
        touch(&known, &[DET_MODEL, REC_MODEL, KEYS_FILE]);
        assert_eq!(find_trio(&known).unwrap().label, "PP-OCRv6 tiny");
        // 通用兜底：表外名字但检测 / 识别 / 字典各一。
        let custom = root.join("custom");
        touch(&custom, &["foo_det.rten", "foo_rec.rten", "foo_dict.txt"]);
        assert_eq!(find_trio(&custom).unwrap().label, "自定义组合");
        // 小语种：文件名全不一样，表内命中带出家族名。
        let latin = root.join("latin");
        touch(
            &latin,
            &[
                "ppocrv5_mobile_det.rten",
                "ppocrv5_rec_latin.rten",
                "ppocrv5_dict_latin.txt",
            ],
        );
        assert_eq!(find_trio(&latin).unwrap().label, "PP-OCRv5 拉丁语");
        // 缺字典：只有两件，不认。
        let partial = root.join("partial");
        touch(&partial, &["foo_det.rten", "foo_rec.rten"]);
        assert!(find_trio(&partial).is_none());
        // 歧义：两个检测模型并存，不认。
        let ambiguous = root.join("ambiguous");
        touch(
            &ambiguous,
            &["a_det.rten", "b_det.rten", "a_rec.rten", "a_dict.txt"],
        );
        assert!(find_trio(&ambiguous).is_none());
        // 空目录：不认。
        let empty = root.join("empty");
        touch(&empty, &[]);
        assert!(find_trio(&empty).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 离线端到端回归：真实加载仓库内三件套、跑通识别与引擎失效重建。
    ///
    /// 走完整链路（模型解析 → 初始化 → RGB 转换 → 推理 → 过滤），再
    /// [`invalidate_engine`] 验证换模型后无需重启即可重建。需真实推理，用
    /// `cargo test -- --ignored` 单独跑。
    #[test]
    #[ignore = "需要真实模型文件与约 0.2s 推理，常规单测跳过"]
    fn recognize_blank_image_offline_and_reload() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/ocr-models");
        let models = find_trio(&dir).expect("仓库内应自带默认三件套");
        assert_eq!(models.label, "PP-OCRv6 tiny");
        let blank = RgbaImage::from_pixel(64, 64, image::Rgba([255, 255, 255, 255]));
        // 首次识别：走全局引擎懒加载。
        assert!(
            recognize_image(&blank)
                .expect("空白图离线识别应成功")
                .is_empty()
        );
        // 失效缓存后再次识别：模拟设置页切换模型文件，应重新加载并成功。
        invalidate_engine();
        assert!(
            recognize_image(&blank)
                .expect("失效重建后识别应成功")
                .is_empty()
        );
    }
}
