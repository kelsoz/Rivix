//! 录屏交互数据：仅在手动开启数据的录屏期间采集，使用版本化 MP4 UUID 扩展盒保存。

use std::{
    cell::RefCell,
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
    System::LibraryLoader::GetModuleHandleW,
    System::Threading::GetCurrentProcessId,
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
    UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetPhysicalCursorPos, GetWindowRect,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
        PM_REMOVE, PeekMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
        WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MBUTTONDOWN, WM_MBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    },
};

const UUID: [u8; 16] = [
    0x2d, 0x9c, 0xd8, 0x7e, 0x5a, 0xe7, 0x4f, 0xf8, 0x9a, 0xa2, 0x1a, 0xb3, 0x23, 0x0f, 0x1d, 0x0c,
];
const MAGIC: &[u8; 8] = b"RVXINPUT";
const RATE: u16 = 30;
const RECORD_SIZE: u64 = 16;
const HEADER_SIZE: u64 = 40;
const POSITION: u8 = 0;
const MOUSE_DOWN: u8 = 1;
const MOUSE_UP: u8 = 2;
const KEY_DOWN: u8 = 3;
const KEY_UP: u8 = 4;
const RESET: u8 = 5;
// 与 v1 输入记录兼容：旧 OpenCut 忽略未知 kind，新版仍使用同一个隐私扩展盒。
const WINDOW_TOP_LEFT: u8 = 6;
const WINDOW_BOTTOM_RIGHT: u8 = 7;
const WINDOW_INTERVAL_US: u64 = 100_000;
const WINDOW_VALID: u16 = 1;
const WINDOW_DISCONTINUITY: u16 = 2;

/// 录屏媒体时钟，暂停期间冻结；视频写入与数据采集使用同一时间基。
#[derive(Default)]
pub(super) struct Clock(Mutex<ClockState>);

#[derive(Default)]
struct ClockState {
    accumulated: Duration,
    running_since: Option<Instant>,
    started: bool,
    paused: bool,
    finished: bool,
}

impl ClockState {
    fn elapsed(&self, now: Instant) -> Duration {
        self.accumulated
            + self
                .running_since
                .map_or(Duration::ZERO, |start| now.saturating_duration_since(start))
    }

    fn freeze(&mut self, now: Instant) {
        self.accumulated = self.elapsed(now);
        self.running_since = None;
    }
}

impl Clock {
    /// 首个视频写入线程就绪时开始计时，不把编码器初始化算入录制时间。
    pub(super) fn start(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.started && !state.finished {
            state.started = true;
            if !state.paused {
                state.running_since = Some(Instant::now());
            }
        }
    }

    /// 在切换暂停的同一时刻冻结或继续，消除暂停期间的时间。
    pub(super) fn pause(&self, paused: bool) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.finished || state.paused == paused {
            return;
        }
        state.freeze(Instant::now());
        state.paused = paused;
        if state.started && !paused {
            state.running_since = Some(Instant::now());
        }
    }

    /// 结束录制以后不再接收任何输入。
    pub(super) fn finish(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.freeze(Instant::now());
        state.finished = true;
    }

    /// 视频时间轴的当前纳秒位置（暂停时保持不变）。
    pub(super) fn elapsed_ns(&self) -> u64 {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state
            .elapsed(Instant::now())
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64
    }

    fn stamp(&self) -> Option<u64> {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        (state.started && !state.paused && !state.finished).then(|| {
            state
                .elapsed(Instant::now())
                .as_micros()
                .min(u128::from(u64::MAX)) as u64
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Crop {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Crop {
    fn point(self, x: i32, y: i32) -> Option<(u16, u16)> {
        let x = i64::from(x) - i64::from(self.x);
        let y = i64::from(y) - i64::from(self.y);
        if x < 0 || y < 0 || x >= i64::from(self.width) || y >= i64::from(self.height) {
            return None;
        }
        let norm = |v: i64, extent: u32| {
            let max = i64::from(extent.saturating_sub(1).max(1));
            ((v * 65535 + max / 2) / max) as u16
        };
        Some((norm(x, self.width), norm(y, self.height)))
    }

    // 窗口数据使用视频边缘归一化（不是光标像素中心），只保存与录屏相交的矩形。
    fn window_rect(self, rect: RECT) -> Option<WindowRect> {
        if self.width == 0 || self.height == 0 || !self.intersects(rect) {
            return None;
        }
        let x = i64::from(self.x);
        let y = i64::from(self.y);
        let w = i64::from(self.width);
        let h = i64::from(self.height);
        let left = (i64::from(rect.left) - x).clamp(0, w);
        let top = (i64::from(rect.top) - y).clamp(0, h);
        let right = (i64::from(rect.right) - x).clamp(0, w);
        let bottom = (i64::from(rect.bottom) - y).clamp(0, h);
        if left >= right || top >= bottom {
            return None;
        }
        let norm = |v: i64, extent: i64| ((v * 65535 + extent / 2) / extent) as u16;
        Some(WindowRect {
            left: norm(left, w),
            top: norm(top, h),
            right: norm(right, w),
            bottom: norm(bottom, h),
        })
    }

    fn intersects(self, rect: RECT) -> bool {
        i64::from(rect.right) > i64::from(self.x)
            && i64::from(rect.left) < i64::from(self.x) + i64::from(self.width)
            && i64::from(rect.bottom) > i64::from(self.y)
            && i64::from(rect.top) < i64::from(self.y) + i64::from(self.height)
    }
}

/// 一个 16 字节交互记录。鼠标与窗口仅保存成品画面内的归一化坐标；键盘仅保存键码和扫描码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Event {
    time_us: u64,
    a: u16,
    b: u16,
    kind: u8,
    code: u8,
    flags: u16,
}

impl Event {
    fn bytes(self) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.time_us.to_le_bytes());
        bytes[8..10].copy_from_slice(&self.a.to_le_bytes());
        bytes[10..12].copy_from_slice(&self.b.to_le_bytes());
        bytes[12] = self.kind;
        bytes[13] = self.code;
        bytes[14..].copy_from_slice(&self.flags.to_le_bytes());
        bytes
    }
}

// 仅驻内存的窗口标识用于区分切换，不写入 HWND、PID、窗口标题或应用名。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowRect {
    left: u16,
    top: u16,
    right: u16,
    bottom: u16,
}

#[derive(Default)]
struct WindowTracker {
    observed: bool,
    foreground: usize,
    rect: Option<WindowRect>,
    next_bounds_us: u64,
}

impl WindowTracker {
    fn should_sample(&self, time_us: u64, foreground: usize) -> bool {
        !self.observed || self.foreground != foreground || time_us >= self.next_bounds_us
    }

    // 矩形不变不产生记录；切换窗口、恢复录制、失效/重新有效时设置不连续标志。
    fn observe(
        &mut self,
        time_us: u64,
        foreground: usize,
        rect: Option<WindowRect>,
        events: &mut Vec<Event>,
    ) {
        let first = !self.observed;
        let changed_window = first || self.foreground != foreground;
        let changed_validity = self.rect.is_some() != rect.is_some();
        let changed_rect = self.rect != rect;
        self.observed = true;
        self.foreground = foreground;
        self.rect = rect;
        self.next_bounds_us = time_us.saturating_add(WINDOW_INTERVAL_US);
        if !first && !changed_rect && (!changed_window || rect.is_none()) && !changed_validity {
            return;
        }
        // 不相交的前台窗口之间切换无需重复记录空状态。
        // 第一次/恢复仍保留明确状态。
        let flags = (if rect.is_some() { WINDOW_VALID } else { 0 })
            | (if changed_window || changed_validity {
                WINDOW_DISCONTINUITY
            } else {
                0
            });
        let (left, top, right, bottom) =
            rect.map_or((0, 0, 0, 0), |r| (r.left, r.top, r.right, r.bottom));
        events.push(Event {
            time_us,
            a: left,
            b: top,
            kind: WINDOW_TOP_LEFT,
            code: 0,
            flags,
        });
        events.push(Event {
            time_us,
            a: right,
            b: bottom,
            kind: WINDOW_BOTTOM_RIGHT,
            code: 0,
            flags,
        });
    }

    fn reset_for_resume(&mut self) {
        // 暂停间隔被去除；恢复时强制重新观测，绝不跨暂停插值。
        self.observed = false;
        self.next_bounds_us = 0;
    }
}

// 优先读取 DWM 可见窗框，去掉透明缩放边界，不记录自身悬浮控制条。
fn visible_foreground_rect(hwnd: HWND) -> Option<RECT> {
    if hwnd.0.is_null() || unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() } {
        return None;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return None;
    }
    let mut cloaked = 0u32;
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked != 0
    {
        return None;
    }
    let mut rect = RECT::default();
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_err()
    {
        unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    }
    (rect.left < rect.right && rect.top < rect.bottom).then_some(rect)
}

struct State {
    crop: Crop,
    clock: Arc<Clock>,
    events: Vec<Event>,
    button_mask: u8,
    keys: [bool; 256],
    was_active: bool,
    next_sample_us: u64,
    window: WindowTracker,
}

impl State {
    fn new(crop: Crop, clock: Arc<Clock>) -> Self {
        Self {
            crop,
            clock,
            events: Vec::with_capacity(1800),
            button_mask: 0,
            keys: [false; 256],
            was_active: false,
            next_sample_us: 0,
            window: WindowTracker::default(),
        }
    }

    fn mouse(&mut self, time_us: u64, x: i32, y: i32, kind: u8, code: u8) {
        let inside = self.crop.point(x, y);
        if kind == MOUSE_DOWN {
            if inside.is_none() {
                return;
            }
            self.button_mask |= 1 << (code - 1);
        } else if kind == MOUSE_UP {
            if self.button_mask & (1 << (code - 1)) == 0 {
                return;
            }
            self.button_mask &= !(1 << (code - 1));
        }
        // 离开录制区域仅保存不可见标志；不记录区域外的屏幕位置。
        let (a, b) = inside.unwrap_or_default();
        self.events.push(Event {
            time_us,
            a,
            b,
            kind,
            code,
            flags: u16::from(inside.is_some()) | (u16::from(self.button_mask) << 1),
        });
    }

    fn modifiers(&self) -> u8 {
        let any = |codes: &[usize]| codes.iter().any(|&v| self.keys[v]);
        u8::from(any(&[0x11, 0xa2, 0xa3]))
            | (u8::from(any(&[0x10, 0xa0, 0xa1])) << 1)
            | (u8::from(any(&[0x12, 0xa4, 0xa5])) << 2)
            | (u8::from(any(&[0x5b, 0x5c])) << 3)
    }

    fn key(&mut self, time_us: u64, vk: u32, scan: u32, down: bool, extended: bool, in_view: bool) {
        let Ok(index) = usize::try_from(vk) else {
            return;
        };
        if index >= self.keys.len() {
            return;
        }
        // 只记录前景窗口与录制画面相交的按下事件；已记录按下的松开仍保留。
        // 不解码输入法、Unicode 文本、剪贴板或窗口标题。
        if down {
            if !in_view || self.keys[index] {
                return;
            }
            self.keys[index] = true;
        } else {
            if !self.keys[index] {
                return;
            }
            self.keys[index] = false;
        }
        self.events.push(Event {
            time_us,
            a: vk as u16,
            b: scan as u16,
            kind: if down { KEY_DOWN } else { KEY_UP },
            code: self.modifiers(),
            flags: u16::from(extended),
        });
    }

    fn reset(&mut self, time_us: u64) {
        self.button_mask = 0;
        self.keys.fill(false);
        self.events.push(Event {
            time_us,
            a: 0,
            b: 0,
            kind: RESET,
            code: 0,
            flags: 0,
        });
    }

    fn tick(&mut self) {
        if let Some(time_us) = self.clock.stamp() {
            if !self.was_active {
                self.was_active = true;
                self.next_sample_us = time_us;
                self.window.reset_for_resume();
            }
            if time_us >= self.next_sample_us {
                let mut point = POINT::default();
                // 物理屏幕坐标与录屏光标叠加使用相同裁剪原点。
                if unsafe { GetPhysicalCursorPos(&mut point) }.is_ok() {
                    self.mouse(time_us, point.x, point.y, POSITION, 0);
                }
                // 复用 30Hz 位置采样了解前台切换，窗口位置/尺寸只在变化或 10Hz 检查时查询。
                let foreground = unsafe { GetForegroundWindow() };
                let id = foreground.0 as usize;
                if self.window.should_sample(time_us, id) {
                    let rect = visible_foreground_rect(foreground)
                        .and_then(|rect| self.crop.window_rect(rect));
                    self.window.observe(time_us, id, rect, &mut self.events);
                }
                // 只采集真实当前位置；编码延迟时不补造历史点。
                self.next_sample_us = (((time_us * u64::from(RATE) / 1_000_000) + 1) * 1_000_000)
                    .div_ceil(u64::from(RATE));
                if self.next_sample_us <= time_us {
                    self.next_sample_us = time_us + 1;
                }
            }
        } else if self.was_active {
            self.was_active = false;
            self.reset(self.clock.elapsed_ns() / 1_000);
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

unsafe extern "system" fn mouse_hook(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode >= 0 {
        let event = match wparam.0 as u32 {
            WM_LBUTTONDOWN => Some((MOUSE_DOWN, 1)),
            WM_LBUTTONUP => Some((MOUSE_UP, 1)),
            WM_RBUTTONDOWN => Some((MOUSE_DOWN, 2)),
            WM_RBUTTONUP => Some((MOUSE_UP, 2)),
            WM_MBUTTONDOWN => Some((MOUSE_DOWN, 3)),
            WM_MBUTTONUP => Some((MOUSE_UP, 3)),
            _ => None,
        };
        if let Some((kind, code)) = event {
            // Windows 只在有效钩子回调期间提供该结构，不保留指针。
            let data = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            STATE.with(|state| {
                if let Ok(mut borrowed) = state.try_borrow_mut()
                    && let Some(state) = borrowed.as_mut()
                    && let Some(time) = state.clock.stamp()
                {
                    state.mouse(time, data.pt.x, data.pt.y, kind, code);
                }
            });
        }
    }
    // 只观察事件，始终放行输入，不劫持用户的鼠标操作。
    unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
}

unsafe extern "system" fn keyboard_hook(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode >= 0 {
        let direction = match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
            WM_KEYUP | WM_SYSKEYUP => Some(false),
            _ => None,
        };
        if let Some(down) = direction {
            let data = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            STATE.with(|state| {
                if let Ok(mut borrowed) = state.try_borrow_mut()
                    && let Some(state) = borrowed.as_mut()
                    && let Some(time) = state.clock.stamp()
                {
                    let foreground = unsafe { GetForegroundWindow() };
                    let mut rect = RECT::default();
                    let in_view = !foreground.0.is_null()
                        && unsafe { GetWindowRect(foreground, &mut rect) }.is_ok()
                        && state.crop.intersects(rect);
                    state.key(
                        time,
                        data.vkCode,
                        data.scanCode,
                        down,
                        data.flags.0 & 1 != 0,
                        in_view,
                    );
                }
            });
        }
    }
    // 不拦截、替换或注入键盘输入。
    unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
}

/// 活跃录屏专属的输入观察线程；退出后立即卸载钩子。
pub(super) struct Collector {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Vec<Event>>>,
}

impl Collector {
    /// 启动输入采集。失败时返回错误，不静默创建缺失数据的录屏。
    pub(super) fn start(
        clock: Arc<Clock>,
        origin: (i32, i32),
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let crop = Crop {
            x: origin.0,
            y: origin.1,
            width,
            height,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("rivix-record-input".into())
            .spawn(move || {
                // 独立采集线程使用物理像素 DPI 上下文，GetWindowRect 回退也与录屏选区一致。
                let _ = unsafe {
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
                };
                STATE.with(|state| *state.borrow_mut() = Some(State::new(crop, clock)));
                let module = match unsafe { GetModuleHandleW(None) } {
                    Ok(module) => HINSTANCE(module.0),
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return Vec::new();
                    }
                };
                // 两个低级钩子都在专用消息线程中运行，回调只追加定长记录。
                let mouse = match unsafe {
                    SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), Some(module), 0)
                } {
                    Ok(hook) => hook,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return Vec::new();
                    }
                };
                let keyboard = match unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(module), 0)
                } {
                    Ok(hook) => hook,
                    Err(error) => {
                        let _ = unsafe { UnhookWindowsHookEx(mouse) };
                        let _ = ready_tx.send(Err(error.to_string()));
                        return Vec::new();
                    }
                };
                let _ = ready_tx.send(Ok(()));
                let mut msg = MSG::default();
                while !worker_stop.load(Ordering::Acquire) {
                    // 消息泵与 30Hz 采样独立于视频编码；没有计时器或钩子常驻。
                    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                        unsafe {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                    STATE.with(|state| {
                        if let Ok(mut borrowed) = state.try_borrow_mut()
                            && let Some(state) = borrowed.as_mut()
                        {
                            state.tick();
                        }
                    });
                    thread::sleep(Duration::from_millis(3));
                }
                let _ = unsafe { UnhookWindowsHookEx(keyboard) };
                let _ = unsafe { UnhookWindowsHookEx(mouse) };
                STATE.with(|state| {
                    state
                        .borrow_mut()
                        .take()
                        .map(|state| state.events)
                        .unwrap_or_default()
                })
            })
            .map_err(|error| error.to_string())?;
        let mut collector = Self {
            stop,
            handle: Some(handle),
        };
        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(collector),
            Ok(Err(error)) => {
                let _ = collector.finish();
                Err(error)
            }
            Err(error) => {
                let _ = collector.finish();
                Err(error.to_string())
            }
        }
    }

    /// 关闭钩子并收回录制数据。
    pub(super) fn finish(&mut self) -> Result<Vec<Event>, String> {
        self.stop.store(true, Ordering::Release);
        self.handle.take().map_or(Ok(Vec::new()), |handle| {
            handle
                .join()
                .map_err(|_| "输入采集线程异常退出".to_string())
        })
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// 在完整关闭 FFmpeg 后追加独立 UUID 扩展盒，不转码、不改变已有媒体字节。
pub(super) fn append_mp4(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    frames: u64,
    events: &[Event],
) -> std::io::Result<()> {
    let duration_us = frames.saturating_mul(1_000_000) / u64::from(fps.max(1));
    let count = events.iter().filter(|e| e.time_us < duration_us).count() as u64;
    let size = 24u64 + HEADER_SIZE + count.saturating_mul(RECORD_SIZE);
    let size =
        u32::try_from(size).map_err(|_| std::io::Error::other("交互数据超过 MP4 扩展盒限制"))?;
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let original = file.metadata()?.len();
    let insertion = validate_boxes(&mut file, original)?;
    // 保留末尾 mfra 随机访问索引；不移动任何媒体数据。
    let tail_len = original - insertion;
    if tail_len > 64 * 1024 * 1024 {
        return Err(std::io::Error::other("MP4 索引过大"));
    }
    let mut tail = vec![0; tail_len as usize];
    file.seek(SeekFrom::Start(insertion))?;
    file.read_exact(&mut tail)?;
    file.seek(SeekFrom::Start(insertion))?;
    let result = (|| {
        let mut writer = std::io::BufWriter::new(&mut file);
        writer.write_all(&size.to_be_bytes())?;
        writer.write_all(b"uuid")?;
        writer.write_all(&UUID)?;
        writer.write_all(MAGIC)?;
        writer.write_all(&1u16.to_le_bytes())?;
        writer.write_all(&RATE.to_le_bytes())?;
        writer.write_all(&width.to_le_bytes())?;
        writer.write_all(&height.to_le_bytes())?;
        writer.write_all(&(fps as u16).to_le_bytes())?;
        writer.write_all(&0u16.to_le_bytes())?;
        writer.write_all(&duration_us.to_le_bytes())?;
        writer.write_all(&count.to_le_bytes())?;
        for event in events.iter().filter(|event| event.time_us < duration_us) {
            writer.write_all(&event.bytes())?;
        }
        writer.write_all(&tail)?;
        writer.flush()
    })();
    if result.is_err() {
        // 数据异常也不损坏已完成录制的视频；回退到原文件长度。
        let _ = file
            .seek(SeekFrom::Start(insertion))
            .and_then(|_| file.write_all(&tail));
        let _ = file.set_len(original);
    }
    result
}

fn validate_boxes(file: &mut std::fs::File, length: u64) -> std::io::Result<u64> {
    let mut insertion = length;
    let mut offset = 0u64;
    let mut ftyp = false;
    let mut moov = false;
    let mut mdat = false;
    while offset < length {
        if length - offset < 8 {
            return Err(std::io::Error::other("MP4 末尾盒不完整"));
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let short = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let mut min_size = 8;
        let size = match short {
            0 => {
                return Err(std::io::Error::other(
                    "MP4 最后一个盒延伸至文件末尾，不能安全追加",
                ));
            }
            1 => {
                let mut extended = [0; 8];
                file.read_exact(&mut extended)?;
                min_size = 16;
                u64::from_be_bytes(extended)
            }
            n => u64::from(n),
        };
        if size < min_size || size > length - offset {
            return Err(std::io::Error::other("MP4 盒大小无效"));
        }
        match &header[4..8] {
            b"ftyp" => ftyp = true,
            b"moov" => moov = true,
            b"mdat" => mdat = true,
            b"mfra" if offset + size == length => insertion = offset,
            _ => {}
        }
        offset += size;
    }
    if !ftyp || !moov || !mdat {
        return Err(std::io::Error::other("MP4 尚未完成封装"));
    }
    Ok(insertion)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coordinates_are_video_relative_and_outside_is_hidden() {
        let crop = Crop {
            x: -1600,
            y: 20,
            width: 1600,
            height: 900,
        };
        assert_eq!(crop.point(-1600, 20), Some((0, 0)));
        assert_eq!(crop.point(-1, 919), Some((65535, 65535)));
        assert_eq!(crop.point(0, 20), None);
        let mut state = State::new(crop, Arc::new(Clock::default()));
        state.mouse(3, -1601, 20, POSITION, 0);
        state.mouse(4, -1601, 20, MOUSE_DOWN, 1);
        state.mouse(5, -1000, 200, MOUSE_DOWN, 1);
        state.mouse(6, 123456, 900, MOUSE_UP, 1);
        assert_eq!(state.events.len(), 3);
        assert_eq!(
            (state.events[0].a, state.events[0].b, state.events[0].flags),
            (0, 0, 0)
        );
        assert_eq!(state.events[2].flags, 0);
    }

    #[test]
    fn single_key_and_shortcut_are_recorded_without_repeats_or_outside_keys() {
        let crop = Crop {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let mut state = State::new(crop, Arc::new(Clock::default()));
        state.key(10, 0xa2, 29, true, false, true); // 左 Ctrl
        state.key(20, 86, 47, true, false, true); // V
        state.key(21, 86, 47, true, false, true); // 自动重复不另记
        state.key(22, 86, 47, false, false, false); // 已记录按键在区外松开
        state.key(23, 0xa2, 29, false, false, true);
        state.key(24, 65, 30, true, false, false); // 录制区域外
        state.key(25, 65, 30, false, false, false);
        state.key(26, 82, 19, true, false, true); // 单键 R
        assert_eq!(state.events.len(), 5);
        assert_eq!(state.events[1].code, 1);
        assert_eq!(state.events[4].code, 0);
        assert_eq!(state.events[4].a, 82);
    }

    #[test]
    fn window_bounds_clip_to_physical_recording_area_and_use_edges() {
        let crop = Crop {
            x: -1600,
            y: 20,
            width: 1600,
            height: 900,
        };
        assert_eq!(
            crop.window_rect(RECT {
                left: -2000,
                top: 0,
                right: 100,
                bottom: 1000
            }),
            Some(WindowRect {
                left: 0,
                top: 0,
                right: 65535,
                bottom: 65535
            })
        );
        assert_eq!(
            crop.window_rect(RECT {
                left: -800,
                top: 470,
                right: 0,
                bottom: 920
            }),
            Some(WindowRect {
                left: 32768,
                top: 32768,
                right: 65535,
                bottom: 65535
            })
        );
        assert_eq!(
            crop.window_rect(RECT {
                left: 0,
                top: 0,
                right: 100,
                bottom: 100
            }),
            None
        );
    }

    #[test]
    fn window_records_only_changes_and_marks_discontinuous_switches() {
        let a = WindowRect {
            left: 0,
            top: 0,
            right: 20000,
            bottom: 40000,
        };
        let b = WindowRect {
            left: 100,
            top: 200,
            right: 20100,
            bottom: 40200,
        };
        let mut tracker = WindowTracker::default();
        let mut events = Vec::new();
        assert!(tracker.should_sample(0, 1));
        tracker.observe(0, 1, Some(a), &mut events);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].flags, WINDOW_VALID | WINDOW_DISCONTINUITY);
        assert_eq!(events[0].kind, WINDOW_TOP_LEFT);
        assert_eq!(events[1].kind, WINDOW_BOTTOM_RIGHT);
        assert!(!tracker.should_sample(99_999, 1));
        assert!(tracker.should_sample(99_999, 2));
        tracker.observe(100_000, 1, Some(a), &mut events);
        assert_eq!(events.len(), 2);
        tracker.observe(200_000, 1, Some(b), &mut events);
        assert_eq!(events[2].flags, WINDOW_VALID);
        tracker.observe(201_000, 2, Some(b), &mut events);
        assert_eq!(events[4].flags, WINDOW_VALID | WINDOW_DISCONTINUITY);
        tracker.observe(202_000, 3, None, &mut events);
        assert_eq!(events[6].flags, WINDOW_DISCONTINUITY);
        tracker.observe(203_000, 4, None, &mut events);
        assert_eq!(events.len(), 8);
        tracker.reset_for_resume();
        tracker.observe(203_000, 4, None, &mut events);
        assert_eq!(events.len(), 10);
        assert_eq!(events[8].flags, WINDOW_DISCONTINUITY);
        for pair in events.chunks_exact(2) {
            assert_eq!(pair[0].time_us, pair[1].time_us);
            assert_eq!(pair[0].flags, pair[1].flags);
        }
    }

    #[test]
    fn clock_excludes_pause() {
        let clock = Clock::default();
        assert!(clock.stamp().is_none());
        clock.start();
        clock.pause(true);
        let frozen = clock.elapsed_ns();
        std::thread::sleep(Duration::from_millis(12));
        assert_eq!(frozen, clock.elapsed_ns());
        assert!(clock.stamp().is_none());
        clock.pause(false);
        assert!(clock.stamp().is_some());
        clock.finish();
        assert!(clock.stamp().is_none());
    }

    #[test]
    fn extension_preserves_existing_bytes_and_rejects_open_ended_box() {
        let path =
            std::env::temp_dir().join(format!("rivix-input-test-{}.mp4", std::process::id()));
        let mut base = Vec::new();
        for kind in [b"ftyp", b"moov", b"mdat"] {
            base.extend_from_slice(&8u32.to_be_bytes());
            base.extend_from_slice(kind);
        }
        std::fs::write(&path, &base).unwrap();
        let records = [
            Event {
                time_us: 0,
                a: 16,
                b: 32,
                kind: POSITION,
                code: 0,
                flags: 1,
            },
            Event {
                time_us: 2_000_000,
                a: 0,
                b: 0,
                kind: POSITION,
                code: 0,
                flags: 0,
            },
        ];
        append_mp4(&path, 1920, 1080, 30, 30, &records).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..base.len()], &base);
        assert_eq!(&bytes[base.len() + 4..base.len() + 8], b"uuid");
        assert_eq!(&bytes[base.len() + 8..base.len() + 24], &UUID);
        assert_eq!(&bytes[base.len() + 24..base.len() + 32], MAGIC);
        assert_eq!(
            &bytes[base.len() + 56..base.len() + 64],
            &1u64.to_le_bytes()
        );
        assert_eq!(&bytes[base.len() + 64..], &records[0].bytes());
        base[16..20].copy_from_slice(&0u32.to_be_bytes());
        std::fs::write(&path, &base).unwrap();
        assert!(append_mp4(&path, 1920, 1080, 30, 30, &records).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), base);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[ignore = "需要本机 FFmpeg，生成真实分段 MP4 并验证解码"]
    fn actual_fragmented_mp4_keeps_video_packets() {
        let ffmpeg = super::super::find_ffmpeg().expect("本机 FFmpeg");
        let path =
            std::env::temp_dir().join(format!("rivix-input-real-{}.mp4", std::process::id()));
        let status = super::super::hidden_command(&ffmpeg)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=30",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-g",
                "10",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
            ])
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        let decode = |seek: bool| {
            let mut cmd = super::super::hidden_command(&ffmpeg);
            cmd.args(["-v", "error"]);
            if seek {
                cmd.args(["-ss", "1.1"]);
            }
            let out = cmd
                .args(["-i"])
                .arg(&path)
                .args(["-map", "0:v:0", "-f", "framemd5", "-"])
                .output()
                .unwrap();
            assert!(out.status.success());
            out.stdout
        };
        let before = decode(false);
        let seek_before = decode(true);
        let original = std::fs::read(&path).unwrap();
        let events = [
            Event {
                time_us: 0,
                a: 0,
                b: 0,
                kind: POSITION,
                code: 0,
                flags: 1,
            },
            Event {
                time_us: 120_000,
                a: 30000,
                b: 50000,
                kind: MOUSE_DOWN,
                code: 1,
                flags: 3,
            },
            Event {
                time_us: 160_000,
                a: 30000,
                b: 50000,
                kind: MOUSE_UP,
                code: 1,
                flags: 1,
            },
            Event {
                time_us: 250_000,
                a: 86,
                b: 47,
                kind: KEY_DOWN,
                code: 1,
                flags: 0,
            },
        ];
        let insertion = validate_boxes(
            &mut std::fs::File::open(&path).unwrap(),
            original.len() as u64,
        )
        .unwrap() as usize;
        assert!(insertion < original.len(), "测试素材必须包含末尾 mfra");
        let mut events = events.to_vec();
        let mut windows = WindowTracker::default();
        windows.observe(
            300_000,
            1,
            Some(WindowRect {
                left: 1000,
                top: 2000,
                right: 40000,
                bottom: 50000,
            }),
            &mut events,
        );
        windows.observe(
            500_000,
            1,
            Some(WindowRect {
                left: 1200,
                top: 2000,
                right: 40200,
                bottom: 50000,
            }),
            &mut events,
        );
        windows.observe(
            800_000,
            2,
            Some(WindowRect {
                left: 0,
                top: 0,
                right: 65535,
                bottom: 65535,
            }),
            &mut events,
        );
        append_mp4(&path, 320, 240, 30, 60, &events).unwrap();
        let after = std::fs::read(&path).unwrap();
        assert_eq!(original[..insertion], after[..insertion]);
        assert_eq!(
            original[insertion..],
            after[after.len() - (original.len() - insertion)..]
        );
        assert_eq!(seek_before, decode(true));
        assert_eq!(before, decode(false), "扩展盒前后的视频逐帧哈希必须一致");
        // 文件保留在用户指定的 TEMP，供未来 OpenCut 解析器验证。
        println!("真实 MP4 测试数据：{}", path.display());
    }

    #[test]
    #[ignore = "需要交互式 Windows 桌面，安装并卸载真实钩子"]
    fn live_collector_stops_and_samples_only_during_active_time() {
        let clock = Arc::new(Clock::default());
        // 放在所有真实显示器之外，测试不保存用户实际坐标或键盘内容。
        let mut collector =
            Collector::start(clock.clone(), (i32::MIN / 2, i32::MIN / 2), 100, 100).unwrap();
        clock.start();
        thread::sleep(Duration::from_millis(150));
        clock.pause(true);
        thread::sleep(Duration::from_millis(100));
        clock.pause(false);
        thread::sleep(Duration::from_millis(120));
        clock.finish();
        let events = collector.finish().unwrap();
        assert!(events.iter().filter(|e| e.kind == POSITION).count() >= 4);
        assert!(events.iter().all(|e| matches!(
            e.kind,
            POSITION | RESET | WINDOW_TOP_LEFT | WINDOW_BOTTOM_RIGHT
        )));
        assert!(
            events
                .iter()
                .all(|e| e.flags & WINDOW_VALID == 0 && e.a == 0 && e.b == 0)
        );
        assert!(
            events
                .iter()
                .any(|e| e.kind == WINDOW_TOP_LEFT && e.flags == WINDOW_DISCONTINUITY)
        );
        assert!(events.iter().any(|e| e.kind == RESET));
        assert!(events.windows(2).all(|w| w[0].time_us <= w[1].time_us));
    }
}
