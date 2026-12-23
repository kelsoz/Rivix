//! Windows OCR 后端：WinRT 内存识别与微信独立、按需退出的子进程。

use anyhow::{Context, Result, anyhow, ensure};
use image::RgbaImage;
use std::{
    io::{Read, Write},
    os::windows::{io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Globalization::Language,
    Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::OcrEngine,
    Storage::Streams::DataWriter,
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
    },
    core::{HSTRING, PCWSTR},
};

/// 自动发现用户已安装的微信 4.x 最新 OCR 插件，不下载或分发模型。
pub(super) fn wechat_plugin() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("APPDATA")?)
        .join("Tencent/xwechat/XPlugin/Plugins/WeChatOcr");
    let runtime = wechat_ocr_core::find_wechat_dir().ok()?;
    if !runtime.join("mmmojo_64.dll").is_file() {
        return None;
    }
    std::fs::read_dir(root)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let version: u64 = entry.file_name().to_str()?.parse().ok()?;
            let path = entry.path().join("extracted");
            path.join("wxocr.dll").is_file().then_some((version, path))
        })
        .max_by_key(|(v, _)| *v)
        .map(|(_, p)| p)
}

// WinRT 初始化必须与反初始化发生在同一线程。
struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            RoUninitialize();
        }
    }
}

fn native_engine() -> Result<OcrEngine> {
    // 中文语言包优先支持中英混排；没有中文时用系统首选语言。
    let lang = Language::CreateLanguage(&HSTRING::from("zh-Hans-CN"))?;
    if OcrEngine::IsLanguageSupported(&lang)? {
        Ok(OcrEngine::TryCreateFromLanguage(&lang)?)
    } else {
        Ok(OcrEngine::TryCreateFromUserProfileLanguages()?)
    }
}

/// 检查 Windows 可用 OCR 语言，避免初始化 UI 线程的 COM apartment。
pub(super) fn native_available() -> bool {
    std::thread::spawn(|| -> Result<bool> {
        let _apartment = Apartment::new()?;
        Ok(OcrEngine::AvailableRecognizerLanguages()?.Size()? > 0)
    })
    .join()
    .ok()
    .and_then(Result::ok)
    .unwrap_or(false)
}

/// Windows 原生 OCR，直接传递像素，无磁盘、Python 或 GPU 模型。
pub(super) fn recognize_native(image: &RgbaImage) -> Result<String> {
    let image = image.clone();
    std::thread::spawn(move || -> Result<String> {
        let _apartment = Apartment::new()?;
        let engine = native_engine()?;
        let max = OcrEngine::MaxImageDimension()?;
        let (w, h) = image.dimensions();
        let image = if w.max(h) > max {
            let scale = f64::from(max) / f64::from(w.max(h));
            image::imageops::resize(
                &image,
                ((w as f64 * scale).round() as u32).max(1),
                ((h as f64 * scale).round() as u32).max(1),
                image::imageops::FilterType::Triangle,
            )
        } else {
            image
        };
        // Windows OCR 接收 BGRA8；交换红蓝通道，不改变原始截图。
        let (width, height) = image.dimensions();
        let mut pixels = image.into_raw();
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let writer = DataWriter::new()?;
        writer.WriteBytes(&pixels)?;
        let buffer = writer.DetachBuffer()?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &buffer,
            BitmapPixelFormat::Bgra8,
            width as i32,
            height as i32,
        )?;
        let result = engine.RecognizeAsync(&bitmap)?.join()?;
        let lines = result.Lines()?;
        let mut out = Vec::new();
        for i in 0..lines.Size()? {
            out.push(clean_cjk_spaces(&lines.GetAt(i)?.Text()?.to_string()));
        }
        Ok(out.join("\n"))
    })
    .join()
    .map_err(|_| anyhow!("Windows OCR 线程异常退出"))?
}

// WinRT 将中文每个字分词并插入空格；保留英文和数字间的真实空格。
fn clean_cjk_spaces(text: &str) -> String {
    fn cjk(c: char) -> bool {
        matches!(c as u32, 0x3400..=0x9fff | 0xf900..=0xfaff)
    }
    let chars: Vec<_> = text.chars().collect();
    chars
        .iter()
        .enumerate()
        .filter_map(|(i, &c)| {
            if c == ' ' && i > 0 && i + 1 < chars.len() && cjk(chars[i - 1]) && cjk(chars[i + 1]) {
                None
            } else {
                Some(c)
            }
        })
        .collect()
}

// 微信接口接收文件路径；采用独占临时文件，成功、错误和超时均尝试删除。
struct TempImage(PathBuf);
impl TempImage {
    fn create(image: &RgbaImage) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let home = PathBuf::from(std::env::var_os("USERPROFILE").context("无法定位用户目录")?);
        let root = home.join("Downloads/TEMP");
        std::fs::create_dir_all(&root)?;
        let path = root.join(format!(
            "rivix-ocr-{}-{}-{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        let guard = Self(path);
        use image::ImageEncoder;
        let encoded = image::codecs::png::PngEncoder::new(&mut file).write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgba8,
        );
        drop(file);
        encoded?;
        Ok(guard)
    }
}
impl Drop for TempImage {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// 独占 Windows Job；父进程退出或超时时自动结束本次助手及其 OCR 子进程。
struct Job(HANDLE);
impl Job {
    fn new() -> Result<Self> {
        let job = Self(unsafe { CreateJobObjectW(None, PCWSTR::null())? });
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of_val(&info) as u32,
            )?;
        }
        Ok(job)
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// 启动一次隔离的微信 OCR，等待返回后释放所有进程，不常驻模型。
pub(super) fn recognize_wechat(image: &RgbaImage) -> Result<String> {
    let temp = TempImage::create(image)?;
    let job = Job::new()?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--internal-wechat-ocr")
        .arg(&temp.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .spawn()?;
    // 助手在收到握手字节前不会启动微信；先纳入 Job，杜绝超时后留下孙进程。
    let assigned = unsafe { AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle())) };
    if let Err(error) = assigned {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error.into());
    }
    let mut stdin = child.stdin.take().context("OCR 握手管道不可用")?;
    let mut stdout = child.stdout.take().context("OCR 响应管道不可用")?;
    stdin.write_all(&[1])?;
    drop(stdin);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut data = Vec::new();
        let result = stdout
            .by_ref()
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut data)
            .map(|_| data);
        let _ = tx.send(result);
    });
    let start = Instant::now();
    let result = (|| -> Result<String> {
        let data = rx
            .recv_timeout(Duration::from_secs(15))
            .context("微信 OCR 超时")??;
        ensure!(data.len() <= 16 * 1024 * 1024, "微信 OCR 返回过大");
        let response: serde_json::Value =
            serde_json::from_slice(&data).context("微信 OCR 响应异常")?;
        if let Some(error) = response.get("error").and_then(|v| v.as_str()) {
            return Err(anyhow!("{error}"));
        }
        let text = response
            .get("text")
            .and_then(|v| v.as_str())
            .context("微信 OCR 返回缺失")?
            .to_owned();
        while child.try_wait()?.is_none() && start.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(text)
    })();
    // Job 先释放并结束任何未退出的子进程，再删除临时图片。
    drop(job);
    let _ = child.wait();
    result
}

fn recognize_wechat_file(path: &Path) -> Result<String> {
    let plugin = wechat_plugin().context("微信 OCR 未安装；请先在微信中提取一次图片文字")?;
    let engine = wechat_ocr_core::Config::new()
        .ocr_dir(plugin)
        .connect_timeout(Duration::from_secs(5))
        .request_timeout(Duration::from_secs(8))
        .build()?;
    let mut result = engine.recognize(path)?;
    // 引擎偶尔把密集文本行插错位置；按纵向位置稳定排序，同一行按横向位置。
    // 只对横排的正常方向生效，倒置文本则保留引擎自带方向。
    if result.blocks.len() > 2
        && result
            .blocks
            .first()
            .zip(result.blocks.last())
            .is_some_and(|(a, b)| a.top <= b.top)
    {
        result
            .blocks
            .sort_by(|a, b| a.top.total_cmp(&b.top).then(a.left.total_cmp(&b.left)));
    }
    Ok(result.text())
}

/// 处理内部助手及显式诊断命令；不创建窗口或访问剪贴板。
pub(super) fn dispatch() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    let command = args.next()?;
    let result = if command == "--internal-wechat-ocr" {
        (|| -> Result<String> {
            let mut byte = [0];
            std::io::stdin().read_exact(&mut byte)?;
            ensure!(byte == [1], "无效的 OCR 握手");
            let path = PathBuf::from(args.next().context("缺少 OCR 图片")?);
            recognize_wechat_file(&path)
        })()
    } else if command == "--ocr-image" {
        (|| -> Result<String> {
            let mode = args
                .next()
                .context("缺少 OCR 模式")?
                .to_string_lossy()
                .to_string();
            ensure!(
                matches!(mode.as_str(), "wechat" | "native" | "rapid"),
                "未知 OCR 模式"
            );
            let path = PathBuf::from(args.next().context("缺少 OCR 图片")?);
            let image = image::open(path)?.into_rgba8();
            super::recognize_for_mode(&image, &mode, None)
        })()
    } else {
        return None;
    };
    let (response, code) = match result {
        Ok(text) => (serde_json::json!({"text":text}), 0),
        Err(error) => (serde_json::json!({"error":format!("{error:#}")}), 1),
    };
    let _ = std::io::stdout().write_all(response.to_string().as_bytes());
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chinese_spacing_does_not_change_english_words() {
        assert_eq!(clean_cjk_spaces("截 图 识 字 OCR 123"), "截图识字 OCR 123");
    }
}
