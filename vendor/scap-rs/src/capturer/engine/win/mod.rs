//! Windows 平台屏幕捕获：无光标抓屏，按每屏白电平把 HDR 浮点帧还原为 SDR。
use crate::{
    capturer::{Area, FrameSender, Options, Point, Resolution, Size, StreamControl},
    frame::{BGRAFrame, Frame, FrameType, RGBxFrame},
    targets::{self, Target},
};
mod hdr;
use hdr::{convert_hdr, hdr_lut};
use std::cmp;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    frame::Frame as WCFrame,
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    monitor::Monitor as WCMonitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings as WCSettings,
    },
    window::Window as WCWindow,
};

/// Windows 捕获器结构体
/// 实现 GraphicsCaptureApiHandler trait 处理帧数据
#[derive(Debug)]
struct Capturer {
    pub tx: FrameSender,
    pub crop: Option<Area>,
    pub crop_px: Option<(u32, u32, u32, u32)>,
    // 捕获开始时生成半精度到 sRGB 的查找表，避免逐像素执行幂运算。
    hdr_lut: Option<Vec<u8>>,
    output_bgra: bool,
    stop: Option<Arc<AtomicBool>>,
    paused: Option<Arc<AtomicBool>>,
    min_interval: Option<Duration>,
    single_frame: bool,
    next_due: Option<Instant>,
    // 复用去对齐行缓冲，避免每帧重新分配整屏 Vec。
    scratch: Vec<u8>,
}

/// 捕获设置枚举，支持窗口或显示器捕获
#[derive(Clone)]
enum Settings {
    Window(WCSettings<FlagStruct, WCWindow>),   // 窗口捕获设置
    Display(WCSettings<FlagStruct, WCMonitor>), // 显示器捕获设置
}

/// Windows 捕获流结构体
/// 管理捕获会话的生命周期
pub struct WCStream {
    settings: Settings, // 捕获设置
    capture_control: Option<CaptureControl<Capturer, Box<dyn std::error::Error + Send + Sync>>>, // 捕获控制句柄
}

/// 实现 GraphicsCaptureApiHandler trait
/// 处理帧到达和流关闭事件
impl GraphicsCaptureApiHandler for Capturer {
    type Flags = FlagStruct;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    /// 创建新的捕获器实例
    fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            tx: context.flags.tx,
            crop: context.flags.crop,
            crop_px: context.flags.crop_px,
            hdr_lut: context.flags.sdr_white_scale.map(hdr_lut),
            output_bgra: context.flags.output_bgra,
            stop: context.flags.stop,
            paused: context.flags.paused,
            min_interval: context.flags.min_interval,
            single_frame: context.flags.single_frame,
            next_due: None,
            scratch: Vec::new(),
        })
    }

    /// 帧到达回调函数：在 GPU 读回与 HDR 转换前先判断停止/暂停/限帧，并按选区裁剪读回。
    fn on_frame_arrived(
        &mut self,
        frame: &mut WCFrame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self
            .stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            capture_control.stop();
            return Ok(());
        }
        if self
            .paused
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            self.next_due = None;
            return Ok(());
        }
        if let Some(interval) = self.min_interval {
            let now = Instant::now();
            if let Some(due) = self.next_due {
                if now < due {
                    return Ok(());
                }
                let next = due + interval;
                self.next_due = Some(if now >= next { now + interval } else { next });
            } else {
                self.next_due = Some(now + interval);
            }
        }

        let color_format = frame.color_format();
        let fw = frame.width();
        let fh = frame.height();

        let clamped_crop = if let Some((cx, cy, cw, ch)) = self.crop_px {
            let x0 = cx.min(fw.saturating_sub(2));
            let y0 = cy.min(fh.saturating_sub(2));
            let w = cw.min(fw.saturating_sub(x0)).max(2);
            let h = ch.min(fh.saturating_sub(y0)).max(2);
            if x0 == 0 && y0 == 0 && w == fw && h == fh {
                None
            } else {
                Some((x0, y0, w, h))
            }
        } else if let Some(area) = &self.crop {
            let x0 = (area.origin.x.max(0.0) as u32).min(fw.saturating_sub(2));
            let y0 = (area.origin.y.max(0.0) as u32).min(fh.saturating_sub(2));
            let w = (area.size.width.max(2.0) as u32)
                .min(fw.saturating_sub(x0))
                .max(2);
            let h = (area.size.height.max(2.0) as u32)
                .min(fh.saturating_sub(y0))
                .max(2);
            if x0 == 0 && y0 == 0 && w == fw && h == fh {
                None
            } else {
                Some((x0, y0, w, h))
            }
        } else {
            None
        };

        let display_time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
        let hdr_lut = self.hdr_lut.as_deref();
        let output_bgra = self.output_bgra;
        let build_frame = |width: i32, height: i32, raw: &[u8]| -> Result<Frame, Self::Error> {
            let built = match color_format {
                ColorFormat::Rgba16F => {
                    let lut = hdr_lut.ok_or("HDR 白电平转换表缺失")?;
                    let data = convert_hdr(raw, lut, output_bgra)?;
                    if output_bgra {
                        Frame::BGRA(BGRAFrame {
                            display_time,
                            width,
                            height,
                            data,
                        })
                    } else {
                        Frame::RGBx(RGBxFrame {
                            display_time,
                            width,
                            height,
                            data,
                        })
                    }
                }
                ColorFormat::Rgba8 => Frame::RGBx(RGBxFrame {
                    display_time,
                    width,
                    height,
                    data: raw.to_vec(),
                }),
                ColorFormat::Bgra8 => Frame::BGRA(BGRAFrame {
                    display_time,
                    width,
                    height,
                    data: raw.to_vec(),
                }),
            };
            Ok(built)
        };

        let out_frame = match clamped_crop {
            Some((x0, y0, w, h)) => {
                let cropped_buffer = frame.buffer_crop(x0, y0, x0 + w, y0 + h)?;
                let raw = cropped_buffer.as_nopadding_buffer(&mut self.scratch);
                build_frame(w as i32, h as i32, raw)?
            }
            None => {
                let frame_buffer = frame.buffer()?;
                let raw = frame_buffer.as_nopadding_buffer(&mut self.scratch);
                build_frame(fw as i32, fh as i32, raw)?
            }
        };

        if self
            .tx
            .send_frame(Ok(out_frame), self.stop.as_deref())
            .is_err()
        {
            capture_control.stop();
            return Ok(());
        }
        if self.single_frame {
            capture_control.stop();
        }
        Ok(())
    }

    /// 流关闭回调函数
    fn on_closed(&mut self) -> Result<(), Self::Error> {
        log::debug!("屏幕捕获流已关闭");
        self.tx.close();
        Ok(())
    }
}

// Windows 10 旧版本不支持切换捕获边框；兼容性检测或授权失败时仍允许正常捕获。
fn capture_border_settings() -> DrawBorderSettings {
    if !GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
        return DrawBorderSettings::Default;
    }

    // 每个进程只请求一次授权，避免多屏截图和重复录屏增加延迟。
    static ACCESS: std::sync::Once = std::sync::Once::new();
    ACCESS.call_once(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("rivix-borderless-access".into())
            .spawn(move || {
                request_borderless_access();
                let _ = tx.send(());
            });
        match spawned {
            Ok(_) => {
                // 限制等待时间，避免系统授权窗口阻塞截图或录屏。
                if rx.recv_timeout(Duration::from_secs(2)).is_err() {
                    log::warn!("等待无边框捕获授权超时，继续启动屏幕捕获");
                }
            }
            Err(error) => log::warn!("无法启动无边框捕获授权线程：{error}"),
        }
    });
    DrawBorderSettings::WithoutBorder
}

// 按微软文档请求隐藏捕获边框；最终是否隐藏仍由 Windows 隐私设置决定。
fn request_borderless_access() {
    use windows::{
        Graphics::Capture::{GraphicsCaptureAccess, GraphicsCaptureAccessKind},
        Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus,
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    };

    // 独立线程使用多线程套间，不改变调用方线程的 COM 初始化状态。
    if let Err(error) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        log::warn!("初始化无边框捕获授权线程失败：{error}");
        return;
    }
    let result = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        .and_then(|operation| operation.join());
    match result {
        Ok(AppCapabilityAccessStatus::Allowed) => log::debug!("系统已允许隐藏屏幕捕获边框"),
        Ok(status) => log::warn!("未获得无边框捕获授权：{status:?}"),
        Err(error) => log::warn!("请求无边框捕获权限失败，继续尝试捕获：{error}"),
    }
    // WinRT 对象已释放，清理当前线程的初始化状态。
    unsafe { RoUninitialize() };
}

// 无边框会话启动失败时，以系统默认边框重试一次，避免捕获功能不可用。
fn start_with_border_fallback<T>(
    settings: &WCSettings<FlagStruct, T>,
) -> Result<
    CaptureControl<Capturer, Box<dyn std::error::Error + Send + Sync>>,
    windows_capture::capture::GraphicsCaptureApiError<Box<dyn std::error::Error + Send + Sync>>,
>
where
    T: TryInto<windows_capture::settings::GraphicsCaptureItemType> + Clone + Send + 'static,
{
    match Capturer::start_free_threaded(settings.clone()) {
        Err(
            error @ windows_capture::capture::GraphicsCaptureApiError::GraphicsCaptureApiError(_),
        ) if settings.draw_border() == DrawBorderSettings::WithoutBorder => {
            log::warn!("无边框捕获启动失败，回退到系统默认边框：{error}");
            let fallback = WCSettings::new(
                settings.item().clone(),
                settings.cursor_capture(),
                DrawBorderSettings::Default,
                settings.secondary_window(),
                settings.minimum_update_interval(),
                settings.dirty_region(),
                settings.color_format(),
                settings.flags().clone(),
            );
            Capturer::start_free_threaded(fallback)
        }
        result => result,
    }
}

impl WCStream {
    /// 启动屏幕捕获
    pub fn start_capture(&mut self) {
        let cc = match &self.settings {
            Settings::Display(st) => start_with_border_fallback(st).unwrap(),
            Settings::Window(st) => start_with_border_fallback(st).unwrap(),
        };

        self.capture_control = Some(cc)
    }

    /// 停止屏幕捕获（幂等，未启动或已停止时不 panic）。
    pub fn stop_capture(&mut self) {
        if let Some(capture_control) = self.capture_control.take() {
            let _ = capture_control.stop();
        }
    }
}

/// 查询目标显示器的 HDR 白电平倍率；普通 SDR 屏返回空值。
fn target_white_scale(target: &Target) -> anyhow::Result<Option<f32>> {
    use windows::Win32::{
        Devices::Display::*,
        Foundation::ERROR_INSUFFICIENT_BUFFER,
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
        },
    };
    // HMONITOR 与 DisplayConfig 的适配器/目标 ID 不同，必须用 GDI 设备名配对。
    unsafe {
        let monitor = match target {
            Target::Display(display) => display.raw_handle,
            Target::Window(window) => {
                MonitorFromWindow(window.raw_handle, MONITOR_DEFAULTTONEAREST)
            }
        };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, (&raw mut info).cast()).as_bool() {
            anyhow::bail!("查询显示器设备名失败");
        }
        // 拔插显示器可能改变缓冲区大小，最多重取三次，不缓存失效拓扑。
        for _ in 0..3 {
            let (mut path_count, mut mode_count) = (0, 0);
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
                .ok()?;
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
            let result = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            );
            if result == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            result.ok()?;
            for path in paths.iter().take(path_count as usize) {
                let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
                name.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of_val(&name) as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                };
                let result = DisplayConfigGetDeviceInfo(&mut name.header);
                if result != 0 {
                    anyhow::bail!("查询显示源失败：{result}");
                }
                if name.viewGdiDeviceName != info.szDevice {
                    continue;
                }
                let mut color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
                color.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size: std::mem::size_of_val(&color) as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                };
                let result = DisplayConfigGetDeviceInfo(&mut color.header);
                if result != 0 {
                    anyhow::bail!("查询 HDR 状态失败：{result}");
                }
                if color.Anonymous.value & 2 == 0 {
                    return Ok(None);
                }
                let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
                white.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: std::mem::size_of_val(&white) as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                };
                let result = DisplayConfigGetDeviceInfo(&mut white.header);
                if result != 0 || white.SDRWhiteLevel == 0 {
                    anyhow::bail!("查询 SDR 白电平失败：{result}");
                }
                // Windows 的 1000 对应 80 nit，不能把屏幕增强后的白点直接当作 sRGB 白色。
                let scale = white.SDRWhiteLevel as f32 / 1000.0;
                log::info!("HDR 浮点捕获，SDR 白电平倍率 {scale}");
                return Ok(Some(scale));
            }
            anyhow::bail!("未找到捕获屏幕的显示配置");
        }
        anyhow::bail!("显示拓扑持续变化，无法读取 HDR 配置")
    }
}

/// 标志结构体，包含通道和裁剪区域
#[derive(Clone, Debug)]
struct FlagStruct {
    pub tx: FrameSender,
    pub crop: Option<Area>,
    pub crop_px: Option<(u32, u32, u32, u32)>,
    sdr_white_scale: Option<f32>,
    output_bgra: bool,
    stop: Option<Arc<AtomicBool>>,
    paused: Option<Arc<AtomicBool>>,
    min_interval: Option<Duration>,
    single_frame: bool,
}

/// 创建 Windows 捕获器
/// 根据选项配置创建捕获流和目标
pub(crate) fn create_capturer(
    options: &Options,
    tx: FrameSender,
    control: StreamControl,
) -> (WCStream, Target) {
    // 获取捕获目标，默认使用主显示器
    let target = options
        .target
        .clone()
        .unwrap_or_else(|| Target::Display(targets::get_main_display().expect("获取主显示器失败")));

    // 每次截图重新读取对应显示器，避免 HDR 开关、白电平和混合屏共用旧值。
    let sdr_white_scale = match target_white_scale(&target) {
        Ok(scale) => scale,
        Err(error) => {
            log::warn!("读取显示器 HDR 状态失败，保留八位捕获：{error}");
            None
        }
    };
    let output_bgra = matches!(options.output_type, FrameType::BGRAFrame);
    let color_format = match (sdr_white_scale, output_bgra) {
        (Some(_), _) => ColorFormat::Rgba16F,
        (None, true) => ColorFormat::Bgra8,
        (None, false) => ColorFormat::Rgba8,
    };

    // Rupix 只需要无光标截图，避免 rgpui 默认录入的指针固定在冻结帧上。
    let show_cursor = CursorCaptureSettings::WithoutCursor;

    // 所有 Windows 捕获路径统一尝试隐藏系统黄框，旧系统使用默认边框。
    let border_settings = capture_border_settings();

    // 根据目标类型创建捕获设置
    let settings = match target.clone() {
        Target::Display(display) => Settings::Display(WCSettings::new(
            WCMonitor::from_raw_hmonitor(display.raw_handle.0),
            show_cursor,
            border_settings,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            color_format,
            FlagStruct {
                tx,
                crop: control.crop_px.is_none().then(|| get_crop_area(options)),
                crop_px: control.crop_px,
                sdr_white_scale,
                output_bgra,
                stop: control.stop,
                paused: control.paused,
                min_interval: control.min_interval,
                single_frame: control.single_frame,
            },
        )),
        Target::Window(window) => Settings::Window(WCSettings::new(
            WCWindow::from_raw_hwnd(window.raw_handle.0),
            show_cursor,
            border_settings,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            color_format,
            FlagStruct {
                tx,
                crop: control.crop_px.is_none().then(|| get_crop_area(options)),
                crop_px: control.crop_px,
                sdr_white_scale,
                output_bgra,
                stop: control.stop,
                paused: control.paused,
                min_interval: control.min_interval,
                single_frame: control.single_frame,
            },
        )),
    };

    (
        WCStream {
            settings,
            capture_control: None,
        },
        target,
    )
}

/// 获取输出帧尺寸
/// 根据裁剪区域和分辨率选项计算最终输出尺寸
pub fn get_output_frame_size(options: &Options) -> [u32; 2] {
    let crop_area = get_crop_area(options);

    let mut output_width = (crop_area.size.width) as u32;
    let mut output_height = (crop_area.size.height) as u32;

    // 应用分辨率限制
    match options.output_resolution {
        Resolution::Captured => {} // 使用原始分辨率
        _ => {
            let [resolved_width, resolved_height] = options
                .output_resolution
                .value((crop_area.size.width as f32) / (crop_area.size.height as f32));
            // 取较小值以确保不超过目标分辨率
            output_width = cmp::min(output_width, resolved_width);
            output_height = cmp::min(output_height, resolved_height);
        }
    }

    // 确保尺寸为偶数
    output_width -= output_width % 2;
    output_height -= output_height % 2;

    [output_width, output_height]
}

/// 获取绝对值坐标（考虑缩放因子）
fn get_absolute_value(value: f64, scale_factor: f64) -> f64 {
    let value = (value * scale_factor).floor();
    value + value % 2.0
}

/// 获取裁剪区域
/// 根据选项和目标尺寸计算实际裁剪区域
pub fn get_crop_area(options: &Options) -> Area {
    // 获取捕获目标
    let target = options
        .target
        .clone()
        .unwrap_or_else(|| Target::Display(targets::get_main_display().expect("获取主显示器失败")));

    // 获取目标尺寸
    let (width, height) = targets::get_target_dimensions(&target);

    // 获取缩放因子
    let scale_factor = targets::get_scale_factor(&target);

    // 如果指定了裁剪区域，则应用缩放
    options
        .crop_area
        .as_ref()
        .map(|val| Area {
            origin: Point {
                x: get_absolute_value(val.origin.x, scale_factor),
                y: get_absolute_value(val.origin.y, scale_factor),
            },
            size: Size {
                width: get_absolute_value(val.size.width, scale_factor),
                height: get_absolute_value(val.size.height, scale_factor),
            },
        })
        // 否则使用完整目标区域
        .unwrap_or_else(|| Area {
            origin: Point { x: 0.0, y: 0.0 },
            size: Size {
                width: width as f64,
                height: height as f64,
            },
        })
}
