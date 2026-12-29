//! 当前用户的截图与图片编辑请求信箱，仅接受明确的本地操作。
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const TTL: Duration = Duration::from_secs(10);

pub fn is_invocation(mut args: impl Iterator<Item = OsString>) -> bool {
    args.next().is_some_and(|arg| arg == "--capture-ui") && args.next().is_none()
}

pub fn request_path() -> io::Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .filter(|root| Path::new(root).is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no per-user LOCALAPPDATA directory",
            )
        })?;
    Ok(Path::new(&root).join("Rivix").join("capture-ui.request"))
}

pub fn publish() -> io::Result<()> {
    let marker = request_path()?;
    fs::create_dir_all(marker.parent().expect("request has parent"))?;
    let res = publish_at(&marker);
    #[cfg(windows)]
    if res.is_ok() {
        signal_request_event();
    }
    res
}

fn publish_at(marker: &Path) -> io::Result<()> {
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

fn fresh(now: SystemTime, written: SystemTime) -> bool {
    now.duration_since(written).is_ok_and(|age| age <= TTL)
}

pub fn take(marker: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(marker) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    // Do not resolve symlinks or open any content from the mailbox.
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Ok(false);
    }
    let accepted = metadata
        .modified()
        .is_ok_and(|written| fresh(SystemTime::now(), written));
    fs::remove_file(marker)?;
    Ok(accepted)
}

/// 解析显式图片编辑参数，只接受一个本地绝对路径。
pub fn edit_invocation(mut args: impl Iterator<Item = OsString>) -> Option<PathBuf> {
    if args.next()? != "--edit-ui" {
        return None;
    }
    let path = PathBuf::from(args.next()?);
    if args.next().is_some() || !valid_edit_path(&path) {
        return None;
    }
    Some(path)
}

fn valid_edit_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        && path.extension().is_some_and(|ext| {
            ["png", "jpg", "jpeg", "bmp", "webp", "gif", "ico"]
                .iter()
                .any(|s| ext.eq_ignore_ascii_case(s))
        })
}

/// 独立的编辑请求只写入当前用户的运行信箱，不改变原截图。
pub fn publish_edit(path: &Path) -> io::Result<()> {
    use std::io::Write;
    if !valid_edit_path(path) || !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid image path",
        ));
    }
    let marker = edit_request_path()?;
    fs::create_dir_all(marker.parent().expect("request has parent"))?;
    let bytes = serde_json::to_vec(path).map_err(io::Error::other)?;
    if bytes.len() > 32768 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image path too long",
        ));
    }
    // 原子发布：常驻进程绝不读取半写入的路径。
    let temp = marker.with_extension(format!("{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&bytes)?;
        drop(file);
        fs::rename(&temp, &marker)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    } else {
        #[cfg(windows)]
        signal_request_event();
    }
    result
}

/// 当前用户的标注请求文件。
pub fn edit_request_path() -> io::Result<PathBuf> {
    Ok(request_path()?.with_file_name("edit-ui.request"))
}

/// 消费一次新鲜、长度受限的请求；不跟随信箱符号链接。
pub fn take_edit(marker: &Path) -> io::Result<Option<PathBuf>> {
    let metadata = match fs::symlink_metadata(marker) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Ok(None);
    }
    let bytes = if metadata.len() <= 32768
        && metadata
            .modified()
            .is_ok_and(|written| fresh(SystemTime::now(), written))
    {
        fs::read(marker).ok()
    } else {
        None
    };
    fs::remove_file(marker)?;
    Ok(bytes
        .and_then(|b| serde_json::from_slice::<PathBuf>(&b).ok())
        .filter(|p| valid_edit_path(p) && p.is_file()))
}

#[cfg(windows)]
const REQUEST_EVENT_NAME: windows::core::PCWSTR =
    windows::core::w!(r"Local\RivixCaptureRequestEvent");

/// 通知常驻实例立刻检查信箱（配合命名事件实现毫秒级唤醒，无需 150ms 轮询）。
#[cfg(windows)]
fn signal_request_event() {
    use windows::Win32::{
        Foundation::CloseHandle,
        System::Threading::{CreateEventW, SetEvent},
    };
    unsafe {
        if let Ok(handle) = CreateEventW(None, false, false, REQUEST_EVENT_NAME) {
            let _ = SetEvent(handle);
            let _ = CloseHandle(handle);
        }
    }
}

/// Windows 系统事件 + 目录变更双监听：
/// - 本程序 `--capture-ui`/`--edit-ui` 通过命名事件立即唤醒；
/// - 外部程序（如 Smoooth Dock）直接写信箱文件时通过目录变更通知立即唤醒；
/// - 空闲时完全阻塞在内核对象上，零 150ms 轮询唤醒。
#[cfg(windows)]
pub struct RequestWatcher {
    event: isize,
    dir_notify: Option<isize>,
}

#[cfg(windows)]
impl RequestWatcher {
    pub fn new(mailbox_dir: &Path) -> Option<Self> {
        use windows::Win32::{
            Storage::FileSystem::{
                FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
                FindFirstChangeNotificationW,
            },
            System::Threading::CreateEventW,
        };
        use windows::core::HSTRING;
        let _ = fs::create_dir_all(mailbox_dir);
        let event = unsafe { CreateEventW(None, false, false, REQUEST_EVENT_NAME).ok()? };
        let dir_h = HSTRING::from(mailbox_dir.as_os_str());
        let dir_notify = unsafe {
            FindFirstChangeNotificationW(
                &dir_h,
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
            .ok()
            .filter(|h| !h.is_invalid())
            .map(|h| h.0 as isize)
        };
        Some(Self {
            event: event.0 as isize,
            dir_notify,
        })
    }

    /// 阻塞等待任意触发事件或超时兜底（应在后台线程调用）。
    pub fn wait(&self, timeout: Duration) {
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0},
            Storage::FileSystem::FindNextChangeNotification,
            System::Threading::WaitForMultipleObjects,
        };
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let mut handles = [HANDLE(self.event as *mut _), HANDLE::default()];
        let count = if let Some(dn) = self.dir_notify {
            handles[1] = HANDLE(dn as *mut _);
            2
        } else {
            1
        };
        let result = unsafe { WaitForMultipleObjects(&handles[..count], false, ms) };
        if count == 2 && result.0 == WAIT_OBJECT_0.0 + 1 {
            unsafe {
                let _ = FindNextChangeNotification(handles[1]);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for RequestWatcher {
    fn drop(&mut self) {
        use windows::Win32::{
            Foundation::{CloseHandle, HANDLE},
            Storage::FileSystem::FindCloseChangeNotification,
        };
        unsafe {
            let _ = CloseHandle(HANDLE(self.event as *mut _));
            if let Some(dn) = self.dir_notify {
                let _ = FindCloseChangeNotification(HANDLE(dn as *mut _));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_command_requires_one_local_image() {
        let args = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>().into_iter();
        assert_eq!(
            edit_invocation(args(&["--edit-ui", r"C:\Downloads\some image.png"])),
            Some(PathBuf::from(r"C:\Downloads\some image.png"))
        );
        assert!(edit_invocation(args(&["--edit-ui", r"\\server\share\test.png"])).is_none());
        assert!(edit_invocation(args(&["--edit-ui", "relative.png"])).is_none());
        assert!(edit_invocation(args(&["--edit-ui", r"C:\Downloads\a.exe"])).is_none());
        assert!(edit_invocation(args(&["--edit-ui", r"C:\Downloads\a.png", "extra"])).is_none());
    }

    #[test]
    fn recognizes_only_bare_capture_flag() {
        assert!(is_invocation([OsString::from("--capture-ui")].into_iter()));
        assert!(!is_invocation(
            ["--capture-ui", "--full"].map(OsString::from).into_iter()
        ));
        assert!(!is_invocation([OsString::from("--help")].into_iter()));
    }

    #[test]
    fn old_and_future_requests_do_not_trigger() {
        let now = SystemTime::now();
        assert!(fresh(now, now));
        assert!(!fresh(now, now - TTL - Duration::from_secs(1)));
        assert!(!fresh(now, now + Duration::from_secs(1)));
    }

    #[test]
    fn repeated_requests_coalesce_and_mailbox_reopens() -> io::Result<()> {
        let Some(temp) = std::env::var_os("RIVIX_TEST_TEMP") else {
            // The timing/command tests remain useful without a designated scratch folder.
            eprintln!("Set RIVIX_TEST_TEMP to run mailbox file-I/O test");
            return Ok(());
        };
        let marker =
            PathBuf::from(temp).join(format!("capture-ui-test-{}.request", std::process::id()));
        assert!(!take(&marker)?);
        publish_at(&marker)?;
        publish_at(&marker)?;
        assert!(take(&marker)?);
        assert!(!take(&marker)?);
        publish_at(&marker)?;
        assert!(take(&marker)?);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn request_watcher_wakes_immediately_on_signal() {
        let dir = std::env::temp_dir().join(format!("rivix-watch-test-{}", std::process::id()));
        let watcher = RequestWatcher::new(&dir).expect("create watcher");
        signal_request_event();
        let t0 = std::time::Instant::now();
        watcher.wait(Duration::from_secs(2));
        assert!(t0.elapsed() < Duration::from_millis(500));
        let _ = fs::remove_dir_all(&dir);
    }
}
