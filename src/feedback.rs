//! 操作完成反馈：内嵌短快门声，异步播放，不依赖提示窗口或磁盘读取。

/// 图片、文字或颜色已成功复制时立即发声；音频设备不可用不阻断操作。
pub fn completed() {
    #[cfg(target_os = "windows")]
    {
        use windows::{
            Win32::Media::Audio::{PlaySoundA, SND_ASYNC, SND_MEMORY, SND_NODEFAULT},
            core::PCSTR,
        };
        // 异步播放要求缓冲区长期有效，因此直接引用编入程序的静态 WAV。
        static SOUND: &[u8] = include_bytes!("../assets/shutter.wav");
        unsafe {
            let _ = PlaySoundA(
                PCSTR(SOUND.as_ptr()),
                None,
                SND_ASYNC | SND_MEMORY | SND_NODEFAULT,
            );
        }
    }
}

/// OCR 通知的单行摘要，按大致字宽限制长度，不切断 UTF-8 字符。
/// 仅本机通知传递短摘要，完整结果继续留在剪贴板。
pub fn ocr_preview(text: &str) -> String {
    const WIDTH: usize = 40;
    let mut preview = String::new();
    let mut width = 0;
    for (i, word) in text.split_whitespace().enumerate() {
        for ch in std::iter::once(' ')
            .take(usize::from(i > 0))
            .chain(word.chars())
        {
            if ch.is_control() {
                continue;
            }
            let cost = if ch.is_ascii() { 1 } else { 2 };
            if width + cost > WIDTH {
                preview.push_str("...");
                return preview;
            }
            preview.push(ch);
            width += cost;
        }
    }
    preview
}

// Smoooth Dock 现有的本地 notice 协议，仅传显示用的短文案。
fn dock_notice_payload(title: &str, body: &str) -> Option<Vec<u8>> {
    if title.trim().is_empty() || title.chars().count() > 160 || body.chars().count() > 320 {
        return None;
    }
    let bytes = serde_json::to_vec(&["notice", "success", title, body]).ok()?;
    (bytes.len() <= 4096).then_some(bytes)
}

/// 将操作成功通知交给正在运行的 Smoooth Dock；未运行或未确认时返回 false。
/// 使用现有本地 WM_COPYDATA 协议，不启动子进程，不传完整剪贴板内容。
pub fn dock_success(title: &str, body: &str) -> bool {
    dock_notice_payload(title, body).is_some_and(|bytes| dock_send(&bytes))
}

/// 将显式保存的截图原路径交给综合岛；不改变剪贴板，不复制文件。
pub fn dock_saved_shot(path: &std::path::Path) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    serde_json::to_vec(&["saved-shot", path])
        .ok()
        .is_some_and(|bytes| dock_send(&bytes))
}

/// 将已经保存完成的录屏文件交给综合岛；只传文件引用，不传视频数据。
pub fn dock_saved_recording(path: &std::path::Path) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    serde_json::to_vec(&["saved-recording", path])
        .ok()
        .is_some_and(|bytes| dock_send(&bytes))
}

fn dock_send(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > 4096 {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        use windows::{
            Win32::{
                Foundation::{LPARAM, WPARAM},
                System::DataExchange::COPYDATASTRUCT,
                UI::WindowsAndMessaging::{
                    FindWindowExW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA,
                },
            },
            core::{HSTRING, PCWSTR, w},
        };

        // 显式指定 SMOOTH_HOME 时严格匹配该配置，避免测试实例收到其他配置的通知。
        // 日常便携版不再依赖 AppData 路径；只存在一个协议窗口时才自动发现。
        let home = std::env::var_os("SMOOTH_HOME").map(HSTRING::from);
        let title = home
            .as_ref()
            .map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr()));
        unsafe {
            let Ok(host) = FindWindowExW(None, None, w!("SmoothShellHost"), title) else {
                return false;
            };
            // 多个实例时拒绝猜测，交回原有的本地提示；不广播 OCR 摘要。
            if FindWindowExW(None, Some(host), w!("SmoothShellHost"), title).is_ok() {
                return false;
            }
            let data = COPYDATASTRUCT {
                dwData: 0x53444b31,
                cbData: bytes.len() as u32,
                lpData: bytes.as_ptr() as *mut _,
            };
            let mut accepted = 0usize;
            // 综合岛只接收、排队并立即确认；异常时也不阻塞截图交互太久。
            let sent = SendMessageTimeoutW(
                host,
                WM_COPYDATA,
                WPARAM(0),
                LPARAM(&data as *const _ as isize),
                SMTO_ABORTIFHUNG,
                150,
                Some(&mut accepted),
            );
            sent.0 != 0 && accepted == 1
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = bytes;
        false
    }
}

#[cfg(test)]
mod tests {
    //! 检查内嵌音效格式，测试不实际播放声音。
    #[test]
    fn ocr_preview_is_single_line_and_unicode_safe() {
        assert_eq!(super::ocr_preview("  Hello\r\n\t 世界  "), "Hello 世界");
        assert_eq!(super::ocr_preview(&"中".repeat(20)), "中".repeat(20));
        assert_eq!(
            super::ocr_preview(&"中".repeat(21)),
            format!("{}...", "中".repeat(20))
        );
        assert_eq!(
            super::ocr_preview(&"a".repeat(41)),
            format!("{}...", "a".repeat(40))
        );
    }

    #[test]
    fn dock_notice_uses_display_only_protocol_and_rejects_oversized_text() {
        let msg = super::dock_notice_payload("OCR", "文字已复制到剪贴板").unwrap();
        let fields: Vec<String> = serde_json::from_slice(&msg).unwrap();
        assert_eq!(fields, ["notice", "success", "OCR", "文字已复制到剪贴板"]);
        assert!(super::dock_notice_payload("", "ok").is_none());
        assert!(super::dock_notice_payload("OCR", &"a".repeat(321)).is_none());
    }

    // 手动集成测试：实际发一条不含私人内容的通知，验证便携版协议的确认回执。
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "需要运行 Smoooth Dock，会弹出测试通知"]
    fn dock_live_notice() {
        assert!(super::dock_success("OCR", "望川通知连接测试"));
    }

    #[test]
    fn shutter_is_short_pcm_wave() {
        let sound = include_bytes!("../assets/shutter.wav");
        assert_eq!(&sound[..4], b"RIFF");
        assert_eq!(&sound[8..12], b"WAVE");
        assert!(sound.len() > 44 && sound.len() < 20000);
    }
}
