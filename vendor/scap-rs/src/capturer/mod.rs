/// 屏幕捕获引擎模块，提供底层捕获实现
pub mod engine;

use std::{
    error::Error,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use anyhow::anyhow;

use engine::ChannelItem;

use crate::{
    frame::{Frame, FrameType},
    has_permission, is_supported,
    targets::Target,
};

/// 重新导出输出帧尺寸计算函数
pub use engine::get_output_frame_size;

/// 输出分辨率枚举，支持多种标准分辨率
#[derive(Debug, Clone, Copy, Default)]
pub enum Resolution {
    _480p,  // 480p 分辨率
    _720p,  // 720p 高清分辨率
    _1080p, // 1080p 全高清分辨率
    _1440p, // 1440p 2K 分辨率
    _2160p, // 2160p 4K 分辨率
    _4320p, // 4320p 8K 分辨率

    #[default]
    Captured, // 使用原始捕获分辨率
}

impl Resolution {
    /// 根据宽高比计算实际输出分辨率
    /// 返回 [宽度, 高度] 的像素值
    #[allow(dead_code)]
    fn value(&self, aspect_ratio: f32) -> [u32; 2] {
        match *self {
            Resolution::_480p => [640, (640_f32 / aspect_ratio).floor() as u32],
            Resolution::_720p => [1280, (1280_f32 / aspect_ratio).floor() as u32],
            Resolution::_1080p => [1920, (1920_f32 / aspect_ratio).floor() as u32],
            Resolution::_1440p => [2560, (2560_f32 / aspect_ratio).floor() as u32],
            Resolution::_2160p => [3840, (3840_f32 / aspect_ratio).floor() as u32],
            Resolution::_4320p => [7680, (7680_f32 / aspect_ratio).floor() as u32],
            Resolution::Captured => {
                panic!("不应在 Captured 分辨率类型上调用 .value 方法")
            }
        }
    }
}

/// 二维坐标点结构体
#[derive(Debug, Default, Clone)]
pub struct Point {
    pub x: f64, // X 坐标
    pub y: f64, // Y 坐标
}

/// 尺寸结构体，表示宽度和高度
#[derive(Debug, Default, Clone)]
pub struct Size {
    pub width: f64,  // 宽度
    pub height: f64, // 高度
}

/// 区域结构体，由原点和尺寸定义
#[derive(Debug, Default, Clone)]
pub struct Area {
    pub origin: Point, // 区域原点
    pub size: Size,    // 区域尺寸
}

/// 帧队列投递策略：避免无界通道在消费跟不上时无限占用内存。
#[derive(Debug, Clone, Copy, Default)]
pub enum DeliveryPolicy {
    /// 默认有界队列（容量 8，满时丢弃新帧，不阻塞捕获回调，兼容外部调用方）。
    #[default]
    BoundedDefault,
    /// 只保留最新一帧（适合实时录屏，永不积压旧帧）。
    LatestOnly,
    /// 有界 FIFO 队列并带可中断背压（适合长截图，不丢中间连续帧且停止时不死锁）。
    Bounded(usize),
}

/// 底层捕获流控制参数（Windows 在 GPU 读回与 HDR 转换之前生效）。
#[derive(Debug, Clone, Default)]
pub struct StreamControl {
    /// 物理像素裁剪区域 (x, y, width, height)，直接使用帧坐标，不再乘以缩放因子。
    pub crop_px: Option<(u32, u32, u32, u32)>,
    /// 外部停止标记；置位后在 GPU 读回前直接主动停止底层捕获。
    pub stop: Option<Arc<AtomicBool>>,
    /// 外部暂停标记；置位时跳过 GPU 读回与像素转换。
    pub paused: Option<Arc<AtomicBool>>,
    /// 最小采样间隔（累计时间轴限帧），在 GPU 读回前生效。
    pub min_interval: Option<Duration>,
    /// 首帧投递后立即主动停止捕获流（单帧截图避免等下一帧才退出）。
    pub single_frame: bool,
    /// 通道投递策略。
    pub delivery: DeliveryPolicy,
}

/// 屏幕捕获选项配置
/// 包含帧率、目标、裁剪区域、输出格式等参数
#[derive(Debug, Default, Clone)]
pub struct Options {
    pub fps: u32,                              // 帧率（每秒帧数）
    pub show_cursor: bool,                     // 是否显示鼠标光标
    pub show_highlight: bool,                  // 是否显示高亮效果
    pub target: Option<Target>,                // 捕获目标（显示器或窗口）
    pub crop_area: Option<Area>,               // 裁剪区域（None 表示全屏）
    pub output_type: FrameType,                // 输出帧格式
    pub output_resolution: Resolution,         // 输出分辨率
    pub excluded_targets: Option<Vec<Target>>, // 排除的目标（仅 macOS 支持）
}

#[derive(Debug)]
pub(crate) struct LatestSlot {
    item: Option<anyhow::Result<ChannelItem>>,
    closed: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum FrameSender {
    #[cfg(not(target_os = "windows"))]
    Unbounded(mpsc::Sender<anyhow::Result<ChannelItem>>),
    #[cfg(target_os = "windows")]
    BoundedDropNew(mpsc::SyncSender<anyhow::Result<ChannelItem>>),
    #[cfg(target_os = "windows")]
    BoundedBackpressure(mpsc::SyncSender<anyhow::Result<ChannelItem>>),
    #[cfg(target_os = "windows")]
    Latest(Arc<(Mutex<LatestSlot>, Condvar)>),
}

impl FrameSender {
    #[cfg(target_os = "windows")]
    pub(crate) fn send_frame(
        &self,
        item: anyhow::Result<ChannelItem>,
        stop: Option<&AtomicBool>,
    ) -> Result<(), ()> {
        match self {
            FrameSender::BoundedDropNew(tx) => match tx.try_send(item) {
                Ok(()) | Err(mpsc::TrySendError::Full(_)) => Ok(()),
                Err(mpsc::TrySendError::Disconnected(_)) => Err(()),
            },
            FrameSender::BoundedBackpressure(tx) => {
                let mut pending = item;
                loop {
                    if stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        return Err(());
                    }
                    match tx.try_send(pending) {
                        Ok(()) => return Ok(()),
                        Err(mpsc::TrySendError::Full(returned)) => {
                            pending = returned;
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => return Err(()),
                    }
                }
            }
            FrameSender::Latest(slot) => {
                let (lock, cvar) = &**slot;
                let Ok(mut guard) = lock.lock() else {
                    return Err(());
                };
                if guard.closed {
                    return Err(());
                }
                guard.item = Some(item);
                cvar.notify_one();
                Ok(())
            }
        }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn close(&self) {
        if let FrameSender::Latest(slot) = self {
            let (lock, cvar) = &**slot;
            if let Ok(mut guard) = lock.lock() {
                guard.closed = true;
                cvar.notify_all();
            }
        }
    }
}

pub(crate) enum FrameReceiver {
    Mpsc(mpsc::Receiver<anyhow::Result<ChannelItem>>),
    #[cfg(target_os = "windows")]
    Latest(Arc<(Mutex<LatestSlot>, Condvar)>),
}

impl FrameReceiver {
    fn recv(&self) -> Result<anyhow::Result<ChannelItem>, mpsc::RecvError> {
        match self {
            FrameReceiver::Mpsc(rx) => rx.recv(),
            #[cfg(target_os = "windows")]
            FrameReceiver::Latest(slot) => {
                let (lock, cvar) = &**slot;
                let mut guard = lock.lock().map_err(|_| mpsc::RecvError)?;
                loop {
                    if let Some(item) = guard.item.take() {
                        return Ok(item);
                    }
                    if guard.closed {
                        return Err(mpsc::RecvError);
                    }
                    guard = cvar.wait(guard).map_err(|_| mpsc::RecvError)?;
                }
            }
        }
    }

    fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<anyhow::Result<ChannelItem>, mpsc::RecvTimeoutError> {
        match self {
            FrameReceiver::Mpsc(rx) => rx.recv_timeout(timeout),
            #[cfg(target_os = "windows")]
            FrameReceiver::Latest(slot) => {
                let (lock, cvar) = &**slot;
                let mut guard = lock
                    .lock()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)?;
                if let Some(item) = guard.item.take() {
                    return Ok(item);
                }
                if guard.closed {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
                let (mut guard, _result) = cvar
                    .wait_timeout(guard, timeout)
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)?;
                if let Some(item) = guard.item.take() {
                    return Ok(item);
                }
                if guard.closed {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
                Err(mpsc::RecvTimeoutError::Timeout)
            }
        }
    }

    fn try_recv(&self) -> Result<anyhow::Result<ChannelItem>, mpsc::TryRecvError> {
        match self {
            FrameReceiver::Mpsc(rx) => rx.try_recv(),
            #[cfg(target_os = "windows")]
            FrameReceiver::Latest(slot) => {
                let (lock, _) = &**slot;
                let mut guard = lock
                    .lock()
                    .map_err(|_| mpsc::TryRecvError::Disconnected)?;
                if let Some(item) = guard.item.take() {
                    Ok(item)
                } else if guard.closed {
                    Err(mpsc::TryRecvError::Disconnected)
                } else {
                    Err(mpsc::TryRecvError::Empty)
                }
            }
        }
    }
}

impl Drop for FrameReceiver {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if let FrameReceiver::Latest(slot) = self {
            let (lock, cvar) = &**slot;
            if let Ok(mut guard) = lock.lock() {
                guard.closed = true;
                guard.item = None;
                cvar.notify_all();
            }
        }
    }
}

fn make_channel(policy: DeliveryPolicy) -> (FrameSender, FrameReceiver) {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = policy;
        let (tx, rx) = mpsc::channel();
        (FrameSender::Unbounded(tx), FrameReceiver::Mpsc(rx))
    }
    #[cfg(target_os = "windows")]
    {
        match policy {
            DeliveryPolicy::BoundedDefault => {
                let (tx, rx) = mpsc::sync_channel(8);
                (FrameSender::BoundedDropNew(tx), FrameReceiver::Mpsc(rx))
            }
            DeliveryPolicy::LatestOnly => {
                let slot = Arc::new((
                    Mutex::new(LatestSlot {
                        item: None,
                        closed: false,
                    }),
                    Condvar::new(),
                ));
                (FrameSender::Latest(slot.clone()), FrameReceiver::Latest(slot))
            }
            DeliveryPolicy::Bounded(cap) => {
                let (tx, rx) = mpsc::sync_channel(cap.max(1));
                (FrameSender::BoundedBackpressure(tx), FrameReceiver::Mpsc(rx))
            }
        }
    }
}

/// 屏幕捕获器主类
/// 负责管理屏幕捕获的生命周期
pub struct Capturer {
    engine: engine::Engine, // 底层捕获引擎
    rx: FrameReceiver,      // 帧数据接收通道
}

/// 捕获器构建错误类型
#[derive(Debug)]
pub enum CapturerBuildError {
    NotSupported,         // 平台不支持
    PermissionNotGranted, // 权限未授予
}

impl std::fmt::Display for CapturerBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CapturerBuildError::NotSupported => write!(f, "屏幕捕获不支持"),
            CapturerBuildError::PermissionNotGranted => {
                write!(f, "未获得屏幕捕获权限")
            }
        }
    }
}

impl Error for CapturerBuildError {}

impl Capturer {
    /// 创建新的捕获器实例（已弃用）
    #[deprecated(since = "0.0.6", note = "请使用 build 方法创建新的捕获器实例。")]
    pub fn new(options: Options) -> anyhow::Result<Capturer> {
        let control = StreamControl::default();
        let (tx, rx) = make_channel(control.delivery);
        let engine = engine::Engine::new_with_control(&options, tx, control)?;
        Ok(Capturer { engine, rx })
    }

    /// 使用指定选项构建新的捕获器实例
    pub fn build(options: Options) -> anyhow::Result<Capturer> {
        Self::build_with_control(options, StreamControl::default())
    }

    /// 使用指定选项与流控制参数构建捕获器（支持底层物理裁剪、限帧、暂停、有界/最新帧队列）。
    pub fn build_with_control(
        options: Options,
        control: StreamControl,
    ) -> anyhow::Result<Capturer> {
        if !is_supported() {
            return Err(anyhow!(CapturerBuildError::NotSupported));
        }
        if !has_permission() {
            return Err(anyhow!(CapturerBuildError::PermissionNotGranted));
        }
        let (tx, rx) = make_channel(control.delivery);
        let engine = engine::Engine::new_with_control(&options, tx, control)?;
        Ok(Capturer { engine, rx })
    }

    /// 开始屏幕捕获
    pub fn start_capture(&mut self) {
        self.engine.start();
    }

    /// 停止屏幕捕获
    pub fn stop_capture(&mut self) {
        self.engine.stop();
    }

    /// 获取输出帧的尺寸 [宽度, 高度]
    pub fn get_output_frame_size(&mut self) -> [u32; 2] {
        self.engine.get_output_frame_size()
    }

    /// 获取下一帧数据（阻塞等待）
    pub fn get_next_frame(&self) -> Result<Frame, mpsc::RecvError> {
        loop {
            let data = self.rx.recv()?.map_err(|_| mpsc::RecvError)?;
            if let Some(frame) = self.engine.process_channel_item(data) {
                return Ok(frame);
            }
        }
    }

    /// 获取下一帧数据（带超时，便于停止时迅速退出而不阻塞）。
    pub fn get_next_frame_timeout(&self, timeout: Duration) -> Result<Frame, mpsc::RecvTimeoutError> {
        let data = self
            .rx
            .recv_timeout(timeout)?
            .map_err(|_| mpsc::RecvTimeoutError::Disconnected)?;
        self.engine
            .process_channel_item(data)
            .ok_or(mpsc::RecvTimeoutError::Timeout)
    }

    /// 尝试非阻塞获取下一帧。
    pub fn try_get_next_frame(&self) -> Result<Frame, mpsc::TryRecvError> {
        let data = self
            .rx
            .try_recv()?
            .map_err(|_| mpsc::TryRecvError::Disconnected)?;
        self.engine
            .process_channel_item(data)
            .ok_or(mpsc::TryRecvError::Empty)
    }

    /// 获取当前捕获目标的引用
    pub fn target(&self) -> Option<&Target> {
        self.engine.target()
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        self.engine.stop();
    }
}
