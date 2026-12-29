//! 区域选择浮层：先冻结一张全屏图盖住屏幕，再在上面拖拽画矩形裁剪。
//!
//! 与系统截图 / Snipaste 一致：浮层显示的是截取瞬间的静态首帧（1:1 物理像素），
//! 而不是透明活背景——视频等动态内容会被定住，框选与裁剪严格对应同一帧。
//! 窗口吸附：未拖拽时悬停窗口显示高亮，点击即截该窗口，
//! 拖拽则按自由选区裁剪（独立窗口截图入口已移除，统一走区域截图）。
//! 界面只用 `img` + 纯色 `div`（遮罩条 / 边框 / 徽标），不用 `canvas`。

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::Arc,
};

use rgpui::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, Context, CursorStyle, Div, Entity,
    FocusHandle, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Render, RenderImage, Stateful, Window, WindowBackgroundAppearance,
    WindowKind, WindowOptions, div, img, prelude::*, px, rgb, rgba,
};

use crate::{
    app::{RivixApp, finish_capture, palette},
    capture::{CapturedFrame, cap_log},
    config,
    i18n::{tr, tr_fmt},
    longshot, ocr, picker, qr, record,
};

thread_local! {
    /// 当前框选会话的弱引用，供全局 L 在不重复抓屏的情况下切换长截图模式。
    static ACTIVE_OVERLAY: RefCell<Option<Weak<OverlaySession>>> = const { RefCell::new(None) };
}

/// 一轮多屏浮层的共享会话：任一处完成 / 取消 / 被系统关闭时，统一关掉同轮其余浮层。
pub struct OverlaySession {
    /// 每块屏的浮层窗口句柄（按打开顺序，未打开的位置为 None）。
    handles: RefCell<Vec<Option<AnyWindowHandle>>>,
    /// 本轮是否已结束（结束后其余浮层只关窗、不再重复收尾）。
    finished: Cell<bool>,
    /// 全局 L 是否请求把本轮框选切换为长截图。
    long_requested: Cell<bool>,
}

impl OverlaySession {
    /// 创建一轮浮层会话。
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            handles: RefCell::new(Vec::new()),
            finished: Cell::new(false),
            long_requested: Cell::new(false),
        })
    }

    /// 登记第 `index` 块屏的浮层窗口句柄（句柄在开窗返回后才有）。
    pub(crate) fn register(&self, index: usize, handle: AnyWindowHandle) {
        let mut handles = self.handles.borrow_mut();
        if handles.len() <= index {
            handles.resize(index + 1, None);
        }
        handles[index] = Some(handle);
    }

    /// 本轮是否已结束。
    pub fn is_finished(&self) -> bool {
        self.finished.get()
    }

    /// 请求本轮框选直接切换为长截图，不重新捕获屏幕。
    fn request_long(&self) -> bool {
        if self.finished.get() {
            return false;
        }
        self.long_requested.set(true);
        true
    }

    /// 结束整轮并关闭除 `keep` 以外的浮层；返回是否由本次调用触发结束。
    pub(crate) fn finish<C: AppContext>(&self, keep: Option<usize>, cx: &mut C) -> bool {
        if self.finished.replace(true) {
            return false;
        }
        ACTIVE_OVERLAY.with(|active| {
            let mut active = active.borrow_mut();
            if active
                .as_ref()
                .is_some_and(|weak| std::ptr::eq(Weak::as_ptr(weak), self))
            {
                *active = None;
            }
        });
        let handles = self.handles.borrow().clone();
        for (index, handle) in handles.into_iter().enumerate() {
            if Some(index) == keep {
                continue;
            }
            if let Some(handle) = handle {
                // 其余浮层直接移除；句柄失效（已被系统关掉）时忽略错误。
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        }
        true
    }
}

/// 在每块屏上各打开一层区域选择浮层（多显示器可分别在任意屏幕框选）。
///
/// # 参数
/// - `main`: 主视图实体（裁剪完成后回写预览图 / 取消时恢复状态）。
/// - `cx`: 调用方上下文（可解引用为 `App`）。
/// - `frames`: 每块屏的首帧图片与显示器边界。
/// - `long`: 是否为长截图选区模式。
///
/// # 返回
/// 至少成功打开一层返回 `true`（之后由浮层的完成 / 取消复位状态）；
/// 全部建窗失败返回 `false`，调用方需自行把「截取中」状态复位。
pub fn open_overlays(
    main: Entity<RivixApp>,
    cx: &mut Context<RivixApp>,
    frames: Vec<CapturedFrame>,
    long: bool,
) -> bool {
    if frames.is_empty() {
        return false;
    }
    let session = OverlaySession::new();
    // 多屏同轮截图只枚举一次窗口快照，避免每块屏建窗都在 UI 线程重复遍历顶层窗口。
    let windows = Rc::new(crate::window::list_windows());
    ACTIVE_OVERLAY.with(|active| *active.borrow_mut() = Some(Rc::downgrade(&session)));
    let mut opened = 0;
    for (index, frame) in frames.into_iter().enumerate() {
        // 极少数情况下前一块屏的浮层已结束整轮，不再补开。
        if session.is_finished() {
            break;
        }
        if open_overlay(
            main.clone(),
            cx,
            frame,
            index,
            session.clone(),
            windows.clone(),
            long,
        ) {
            opened += 1;
        }
    }
    if opened == 0 {
        session.finish(None, cx);
    }
    opened > 0
}

/// 把全局 L 转交给当前框选会话，使其原地切换为长截图模式。
///
/// # 返回
/// 存在未结束的框选浮层并已接收请求时返回 `true`。
pub fn request_long_selection(cx: &mut App) -> bool {
    let session = ACTIVE_OVERLAY.with(|active| active.borrow().as_ref().and_then(Weak::upgrade));
    let Some(session) = session else {
        return false;
    };
    if !session.request_long() {
        ACTIVE_OVERLAY.with(|active| *active.borrow_mut() = None);
        return false;
    }
    // Windows 全局热键不会把 L 再投递成普通按键，只能主动重绘浮层读取共享请求。
    cx.refresh_windows();
    true
}

/// 打开单块屏的区域选择浮层。
fn open_overlay(
    main: Entity<RivixApp>,
    cx: &mut Context<RivixApp>,
    frame: CapturedFrame,
    index: usize,
    session: Rc<OverlaySession>,
    windows: Rc<Vec<crate::window::CaptureWindow>>,
    long: bool,
) -> bool {
    let (img_w, img_h) = (frame.img_w, frame.img_h);
    let CapturedFrame {
        pixels,
        display_bounds,
        display_id,
        frame_image,
        ..
    } = frame;
    cap_log(&format!(
        "浮层打开：屏 {index} img={img_w}x{img_h} id={display_id:?} bounds={display_bounds:?}"
    ));
    let session_for_build = session.clone();
    let opened = cx.open_window(
        WindowOptions {
            // 无边框置顶浮层，盖住全屏做选区交互。
            // 背景必须是 Opaque：浮层本就用冻结截图铺满整屏，遮罩、选框、徽标都是在这张
            // 图上做的层内混合，窗口级逐像素 alpha 没有意义；而 X11 下一旦要求 Transparent
            // 就会取 32 位 ARGB visual，在 alpha 合成路径不可用的环境（xrdp / 软件 GL 等）
            // 里写进去的 alpha 恒为 0，整扇浮层被判成全透明——表现为没有遮罩也没有选框。
            // 注意：必须用 Fullscreen 而不是 Windowed——Windowed + Overlay
            // 在 Windows 下 placement 不生效，窗口保持 0x0 不可见。
            titlebar: None,
            window_bounds: Some(crate::window::screenshot_overlay_bounds(display_bounds)),
            // 指定目标显示器：Windows 的 Fullscreen 会铺到该显示器的物理边界，
            // 不指定时永远落在主屏，副屏就没有浮层可选。
            display_id,
            window_background: WindowBackgroundAppearance::Opaque,
            kind: WindowKind::Overlay,
            focus: true,
            // On macOS, reveal after positioning the native panel.
            show: !cfg!(target_os = "macos"),
            ..Default::default()
        },
        move |window, cx| {
            crate::window::prepare_screenshot_overlay(window, display_id);
            // 长截图推流可能早于浮层销毁一帧，先排除自身，避免把遮罩拼进结果。
            if long {
                crate::window::exclude_from_capture(window);
            }
            // 浮层被系统直接关掉（Alt+F4 等）时也要结束整轮并复位状态机，
            // 否则 capturing 永远为 true，之后所有截图入口都会被挡住。
            let main_for_close = main.clone();
            let session_for_close = session_for_build.clone();
            window.on_window_should_close(cx, move |_, cx| {
                if session_for_close.finish(Some(index), cx) {
                    main_for_close.update(cx, |state, cx| {
                        state.capturing = false;
                        state.set_status(&tr("cap.cancelled"), cx);
                    });
                }
                true
            });
            let view = cx.new(|cx| {
                SelectView::new(
                    window,
                    cx,
                    main.clone(),
                    pixels.clone(),
                    img_w,
                    img_h,
                    display_id,
                    display_bounds,
                    frame_image.clone(),
                    session_for_build.clone(),
                    windows.clone(),
                    index,
                    long,
                )
            });
            // 浮层打开即聚焦根视图并激活窗口，使 Esc 立即可用。
            let handle = view.read(cx).focus_handle.clone();
            window.focus(&handle, cx);
            window.activate_window();
            view
        },
    );
    match opened {
        Ok(handle) => {
            session.register(index, *handle);
            cap_log("浮层 open_window 成功");
            true
        }
        Err(error) => {
            cap_log(&format!("浮层 open_window 失败：{error:?}"));
            false
        }
    }
}

/// 区域选择浮层视图：薄遮罩 + 拖拽矩形，抬手裁剪；未拖拽时悬停窗口吸附高亮，点击截取。
struct SelectView {
    /// 主视图实体（回写预览 / 状态）。
    main: Entity<RivixApp>,
    /// 首帧内存像素（裁剪与色卡共用）。
    pixels: Arc<image::RgbaImage>,
    /// 预解码的首帧（浮层背景同步显示用）。
    frame_image: Arc<RenderImage>,
    /// 全图宽（图片像素）。
    img_w: u32,
    /// 全图高（图片像素）。
    img_h: u32,
    /// 浮层逻辑宽（显示器逻辑像素，鼠标坐标空间）。
    view_w: f32,
    /// 浮层逻辑高。
    view_h: f32,
    /// 本屏在桌面物理坐标系中的原点（像素）。
    /// 窗口枚举返回的是桌面全局物理坐标，副屏命中/高亮必须加上这个偏移，
    /// 否则会被当成主屏同位置的窗口（多屏偏移 bug）。
    origin_px: (f32, f32),
    /// 拖拽起点（视图逻辑像素），None 表示未按下。
    anchor: Option<(f32, f32)>,
    /// 拖拽当前点（视图逻辑像素）。
    current: Option<(f32, f32)>,
    /// 最近一次鼠标位置，空格移动与松开后继续缩放都按增量处理，避免选框跳动。
    last_pointer: (f32, f32),
    /// 按住空格时，鼠标移动平移整个选框。
    space_held: bool,
    /// 当前鼠标位置，独立于被空格平移过的选区终点。
    pointer: Option<(f32, f32)>,
    /// 根视图焦点（Esc 取消用）。
    focus_handle: FocusHandle,
    /// 当前吸附高亮的窗口（视图逻辑像素矩形 + 标题），未拖拽时悬停吸附，点击即截该窗口。
    hover: Option<((f32, f32, f32, f32), String)>,
    /// 冻结画面对应的窗口快照，鼠标移动时不再反复枚举系统窗口。
    windows: Rc<Vec<crate::window::CaptureWindow>>,
    /// 本轮多屏浮层的共享会话（完成 / 取消时统一关闭其余屏的浮层）。
    session: Rc<OverlaySession>,
    /// 本浮层对应的屏序号（会话内唯一）。
    index: usize,
    /// 冻结帧后台扫描结果；鼠标移动仅做边界命中，不重复解码。
    qr_codes: Vec<qr::QrCode>,
    /// 所属显示器 ID（启动录屏时用于匹配捕获源）。
    display_id: Option<rgpui::DisplayId>,
    /// 所属显示器逻辑边界（放置录屏边框与控制条）。
    display_bounds: Bounds<Pixels>,
    /// 按 V 进入的录屏准备态（允许调整比例、标准尺寸、格式与音频后再开录）。
    recording_prep: Option<RecordPrepState>,
    /// 是否为长截图选区模式。
    long_capture: bool,
}

/// 按四边命中掩码返回对应的窗口调整大小光标样式。
fn resize_cursor(left: bool, top: bool, right: bool, bottom: bool) -> CursorStyle {
    match (left, top, right, bottom) {
        (true, true, false, false) | (false, false, true, true) => {
            CursorStyle::ResizeUpLeftDownRight
        }
        (false, true, true, false) | (true, false, false, true) => {
            CursorStyle::ResizeUpRightDownLeft
        }
        (true, false, false, false) | (false, false, true, false) => CursorStyle::ResizeLeftRight,
        _ => CursorStyle::ResizeUpDown,
    }
}

/// 录屏准备态下的选区拖动模式。
#[derive(Clone, Copy)]
enum RecDragKind {
    /// 拖动选区内部整体平移。
    Move,
    /// 拖动选区四边或四角进行缩放（带四边掩码：左、上、右、下）。
    Resize(bool, bool, bool, bool),
}

/// 录屏准备态下的选区拖动上下文。
#[derive(Clone, Copy)]
struct RecDragState {
    kind: RecDragKind,
    start_pt: (f32, f32),
    start_rect: (f32, f32, f32, f32),
}

/// 按 V 进入录屏准备态后的交互状态。
struct RecordPrepState {
    rect: (f32, f32, f32, f32),
    ratio: record::AspectPreset,
    format: record::RecordFormat,
    fps: u32,
    system_audio: bool,
    mic_audio: bool,
    show_cursor: bool,
    // 数据模式必须每次启动录屏时主动选择，不写入用户偏好。
    capture_data: bool,
    drag: Option<RecDragState>,
}

/// 准备面板元素和其真实外宽绑定，避免新按钮遗漏在布局尺寸计算之外。
struct PrepBarItem {
    width: f32,
    element: AnyElement,
}

fn prep_row_width(items: &[PrepBarItem], gap: f32) -> f32 {
    items.iter().map(|item| item.width).sum::<f32>() + items.len().saturating_sub(1) as f32 * gap
}

fn prep_row(items: Vec<PrepBarItem>, gap: f32, height: f32) -> Div {
    div()
        .h(px(height))
        .flex()
        .items_center()
        .gap(px(gap))
        .children(items.into_iter().map(|item| item.element))
}

// 纯布局策略：按真实宽度分行，保证每行不超出可用宽度。
fn prep_line_counts(widths: impl IntoIterator<Item = f32>, width: f32, gap: f32) -> Vec<usize> {
    let mut rows = Vec::new();
    let mut count = 0;
    let mut used = 0.0;
    for item in widths {
        if count > 0 && used + gap + item > width {
            rows.push(count);
            count = 0;
            used = 0.0;
        }
        if count > 0 {
            used += gap;
        }
        used += item;
        count += 1;
    }
    if count > 0 {
        rows.push(count);
    }
    rows
}

fn prep_panel_width(
    presets: f32,
    details: f32,
    actions: f32,
    gap: f32,
    padding: f32,
    viewport: f32,
) -> f32 {
    (presets.max(details + gap * 2.0 + actions) + padding)
        .ceil()
        .min((viewport - 16.0).max(1.0))
}

fn pack_prep_rows(items: Vec<PrepBarItem>, width: f32, gap: f32, height: f32) -> Vec<AnyElement> {
    let counts = prep_line_counts(items.iter().map(|item| item.width), width, gap);
    let mut items = items.into_iter();
    counts
        .into_iter()
        .map(|count| prep_row(items.by_ref().take(count).collect(), gap, height).into_any_element())
        .collect()
}

impl SelectView {
    /// 创建选择视图。
    #[allow(clippy::too_many_arguments)]
    fn new(
        _window: &mut Window,
        cx: &mut Context<Self>,
        main: Entity<RivixApp>,
        pixels: Arc<image::RgbaImage>,
        img_w: u32,
        img_h: u32,
        display_id: Option<rgpui::DisplayId>,
        display_bounds: Bounds<Pixels>,
        frame_image: Arc<RenderImage>,
        session: Rc<OverlaySession>,
        windows: Rc<Vec<crate::window::CaptureWindow>>,
        index: usize,
        long_capture: bool,
    ) -> Self {
        let view_w = display_bounds.size.width.as_f32();
        let view_h = display_bounds.size.height.as_f32();
        // 图片物理像素 / 视图逻辑像素 = 该屏缩放比；逻辑原点乘缩放比即物理原点。
        let sx = img_w as f32 / view_w.max(1.0);
        let sy = img_h as f32 / view_h.max(1.0);
        let scan_pixels = pixels.clone();
        // 截图冻结后只扫描一次，任务不阻塞拖框，也不为检测启动计时器。
        cx.spawn(async move |this, cx| {
            let codes = cx
                .background_executor()
                .spawn(async move { qr::detect(&scan_pixels) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.session.is_finished() {
                    view.qr_codes = codes;
                    cx.notify();
                }
            });
        })
        .detach();
        Self {
            main,
            pixels,
            frame_image,
            img_w,
            img_h,
            view_w,
            view_h,
            origin_px: (
                display_bounds.origin.x.as_f32() * sx,
                display_bounds.origin.y.as_f32() * sy,
            ),
            anchor: None,
            current: None,
            last_pointer: (0.0, 0.0),
            space_held: false,
            pointer: None,
            focus_handle: cx.focus_handle(),
            hover: None,
            windows,
            session,
            index,
            qr_codes: Vec::new(),
            display_id,
            display_bounds,
            recording_prep: None,
            long_capture,
        }
    }

    /// 同步全局 L 的模式切换请求，保留当前拖拽状态与选区。
    fn sync_long_mode(&mut self) {
        if self.session.long_requested.get() {
            self.long_capture = true;
        }
    }

    /// 当前选区（视图逻辑像素，起点终点归一化），未拖拽时为 None。
    fn sel_rect(&self) -> Option<(f32, f32, f32, f32)> {
        norm_rect(self.anchor?, self.current?, self.view_w, self.view_h)
    }

    /// 分支命令优先使用有效拖框，否则复用缓存的悬停窗口矩形。
    fn command_rect(&self) -> Option<(f32, f32, f32, f32)> {
        branch_rect(self.sel_rect(), self.hover.as_ref().map(|(rect, _)| *rect))
    }

    /// 视图逻辑像素 → 图片物理像素的缩放比。
    fn scale(&self) -> (f32, f32) {
        (
            self.img_w as f32 / self.view_w.max(1.0),
            self.img_h as f32 / self.view_h.max(1.0),
        )
    }

    /// 当前选区完整包含的首个二维码；物理坐标对应原始冻结图，兼容混合 DPI。
    fn selected_qr(&self) -> Option<&qr::QrCode> {
        let (x, y, w, h) = self.command_rect()?;
        let (sx, sy) = self.scale();
        self.qr_codes
            .iter()
            .find(|code| code.inside((x * sx, y * sy, w * sx, h * sy)))
    }

    /// Q 消费截图会话，复制二维码内容，仅网页地址交给浏览器打开。
    fn open_qr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.is_finished() {
            return;
        }
        let Some(code) = self.selected_qr() else {
            return;
        };
        let text = code.text.clone();
        let url = qr::web_url(&text);
        // 与 T/C 一样清空拖拽，之后的鼠标松开不能覆盖已经复制的地址。
        self.anchor = None;
        self.current = None;
        self.session.finish(Some(self.index), cx);
        cx.write_to_clipboard(rgpui::ClipboardItem::new_string(text));
        crate::feedback::completed();
        self.main.update(cx, |state, cx| {
            state.capturing = false;
            let message = tr(if url.is_some() {
                "qr.opened"
            } else {
                "qr.copied"
            });
            state.set_status(&message, cx);
            crate::toast::show(cx, message);
        });
        window.remove_window();
        cx.refresh_windows();
        if let Some(url) = url {
            cx.open_url(url.as_str());
        }
    }

    /// 左键按下：开始新的拖拽选区（录屏准备态下改为调整或平移选区）。
    fn on_left_down(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        // 鼠标坐标即窗口坐标，根视图铺满窗口，直接可用。
        let p = (ev.position.x.as_f32(), ev.position.y.as_f32());
        self.pointer = Some(p);
        if self.recording_prep.is_some() {
            self.prep_left_down(p, cx);
            return;
        }
        self.anchor = Some(p);
        self.current = Some(p);
        self.last_pointer = p;
        cx.notify();
    }

    /// 鼠标移动：未拖拽时吸附窗口更新高亮，拖拽中更新选区当前点。
    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let p = (ev.position.x.as_f32(), ev.position.y.as_f32());
        self.pointer = Some(p);
        if self.recording_prep.is_some() {
            self.prep_mouse_move(p, cx);
            return;
        }
        // 未按下时悬停吸附窗口（点击即截该窗口），拖拽中只更新选区。
        if self.anchor.is_none() {
            self.update_hover(p, cx);
            cx.notify();
            return;
        }
        self.update_drag(p);
        cx.notify();
    }

    /// 根据鼠标增量调整选区；空格平移时保持宽高，放开空格继续调整终点。
    fn update_drag(&mut self, p: (f32, f32)) {
        let (Some(anchor), Some(current)) = (self.anchor, self.current) else {
            return;
        };
        let delta = (p.0 - self.last_pointer.0, p.1 - self.last_pointer.1);
        self.last_pointer = p;
        if self.space_held {
            let (anchor, current) =
                translate_selection(anchor, current, delta, (self.view_w, self.view_h));
            self.anchor = Some(anchor);
            self.current = Some(current);
        } else {
            self.current = Some((
                (current.0 + delta.0).clamp(0.0, self.view_w),
                (current.1 + delta.1).clamp(0.0, self.view_h),
            ));
        }
    }

    /// 按视图坐标更新窗口吸附高亮（未拖拽时悬停调用）。
    fn update_hover(&mut self, p: (f32, f32), cx: &mut Context<Self>) {
        // 视图坐标换算到桌面全局物理像素做命中：先乘缩放比，再加本屏物理原点。
        let (sx, sy) = self.scale();
        let gx = (self.origin_px.0 + p.0 * sx).round() as i32;
        let gy = (self.origin_px.1 + p.1 * sy).round() as i32;
        let hit = self
            .windows
            .iter()
            .find(|w| w.contains(gx, gy))
            .and_then(|w| {
                view_rect_from_physical(
                    w.rect,
                    self.origin_px,
                    (sx, sy),
                    (self.view_w, self.view_h),
                )
                .map(|rect| (rect, w.title.clone()))
            });
        // 高亮不变时不刷新，避免每帧重排。
        if hit.as_ref().map(|(r, _)| *r) != self.hover.as_ref().map(|(r, _)| *r) {
            self.hover = hit;
            cx.notify();
        }
    }

    /// C 复制当前光标像素的 HEX 并结束整轮截图；无需拖出选区，也不裁剪或保存图片。
    fn copy_color(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.is_finished() {
            return;
        }
        let Some(pointer) = self.pointer else {
            return;
        };
        let sample = picker::pointer_pixel(pointer, self.scale(), (self.img_w, self.img_h));
        let Some((r, g, b)) = picker::sample_at(&self.pixels, sample.0, sample.1) else {
            return;
        };
        let hex = picker::rgb_to_hex(r, g, b);
        // 消费会话和拖拽，之后放开鼠标不能再走普通截图收尾。
        self.anchor = None;
        self.current = None;
        self.session.finish(Some(self.index), cx);
        cx.write_to_clipboard(rgpui::ClipboardItem::new_string(hex.clone()));
        crate::feedback::completed();
        self.main.update(cx, |state, cx| {
            state.capturing = false;
            let message = tr_fmt("picker.copied", &[("hex", &hex)]);
            state.set_status(&message, cx);
            crate::toast::show(cx, message);
        });
        window.remove_window();
        cx.refresh_windows();
    }

    /// 左键抬起：拖拽出选区则裁剪，点击窗口则截该窗口（录屏准备态下仅结束调整拖动）。
    fn on_left_up(&mut self, ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ref mut prep) = self.recording_prep {
            prep.drag = None;
            cx.notify();
            return;
        }
        self.update_drag((ev.position.x.as_f32(), ev.position.y.as_f32()));
        // anchor 取走后置空：拖出窗口松开会再来一次 mouse_up_out，
        // 不清空会导致 finish 重复执行（双裁剪、双预览窗口）。
        let Some(anchor) = self.anchor.take() else {
            return;
        };
        let cur = self.current.unwrap_or(anchor);
        // 用取出的起点直接算矩形（anchor 已清空防重入，不走 sel_rect）。
        let Some((x, y, w, h)) = norm_rect(anchor, cur, self.view_w, self.view_h) else {
            // 纯点击无位移：悬停在窗口上则截该窗口，否则不关闭允许重新拖拽。
            if let Some(((hx, hy, hw, hh), _)) = self.hover.clone() {
                self.finish(window, cx, (hx, hy, hw, hh));
            } else {
                self.current = None;
                cx.notify();
            }
            return;
        };
        // 极小拖动视为点击：悬停在窗口上则直接截该窗口（区域模式吸附窗口）；
        // 空白处点按仍视为误触，不关闭，允许重新拖拽。
        if w < 5.0 || h < 5.0 {
            if let Some(((hx, hy, hw, hh), _)) = self.hover.clone() {
                self.finish(window, cx, (hx, hy, hw, hh));
            } else {
                self.current = None;
                cx.notify();
            }
            return;
        }
        self.finish(window, cx, (x, y, w, h));
    }

    /// 按 V 键从常规截图切换至录屏准备态，沿用当前选区或窗口高亮（无选区时默认居中 1280×720）。
    fn enter_recording_prep(&mut self, cx: &mut Context<Self>) {
        if self.session.is_finished() || self.recording_prep.is_some() {
            return;
        }
        let (sx, sy) = self.scale();
        let initial_rect = self.command_rect().unwrap_or_else(|| {
            let lw = (1280.0 / sx.max(0.1)).min(self.view_w * 0.8);
            let lh = (720.0 / sy.max(0.1)).min(self.view_h * 0.8);
            ((self.view_w - lw) * 0.5, (self.view_h - lh) * 0.5, lw, lh)
        });
        // 消费截图拖拽态，松开鼠标后不再走截图提交。
        self.anchor = None;
        self.current = None;
        self.hover = None;
        let cfg = config::load().record;
        self.recording_prep = Some(RecordPrepState {
            rect: initial_rect,
            ratio: record::AspectPreset::Free,
            format: record::RecordFormat::from_config(&cfg.format),
            fps: cfg.fps.clamp(15, 60),
            system_audio: cfg.system_audio,
            mic_audio: cfg.mic_audio,
            show_cursor: cfg.show_cursor,
            capture_data: false,
            drag: None,
        });
        cx.notify();
    }

    /// 立即锁定长截图选区并进入准备态，复用录屏的选区移动与缩放交互。
    fn enter_long_prep(&mut self, rect: (f32, f32, f32, f32), cx: &mut Context<Self>) {
        // 消费原来的鼠标拖拽；后续鼠标移动或松开都不能提交截图。
        self.enter_recording_prep(cx);
        if let Some(prep) = self.recording_prep.as_mut() {
            prep.rect = rect;
            prep.drag = None;
        }
        self.space_held = false;
        self.session.request_long();
        self.sync_long_mode();
        cx.notify();
    }

    /// 录屏准备态下按下左键：边缘/角点缩放（14px 热区），框内平移，框外按住拖动可重画新框。
    fn prep_left_down(&mut self, p: (f32, f32), cx: &mut Context<Self>) {
        let Some(ref mut prep) = self.recording_prep else {
            return;
        };
        let (rx, ry, rw, rh) = prep.rect;
        let tol = 14.0;
        let in_y = p.1 >= ry - tol && p.1 <= ry + rh + tol;
        let in_x = p.0 >= rx - tol && p.0 <= rx + rw + tol;
        let edge_l = in_y && (p.0 - rx).abs() <= tol;
        let edge_r = in_y && (p.0 - (rx + rw)).abs() <= tol;
        let edge_t = in_x && (p.1 - ry).abs() <= tol;
        let edge_b = in_x && (p.1 - (ry + rh)).abs() <= tol;

        let kind = if edge_l || edge_r || edge_t || edge_b {
            RecDragKind::Resize(edge_l, edge_t, edge_r, edge_b)
        } else if p.0 >= rx && p.0 <= rx + rw && p.1 >= ry && p.1 <= ry + rh {
            RecDragKind::Move
        } else {
            // 点击在选区外时先保持原选区，避免误触丢失；开始拖出新框后再替换。
            RecDragKind::Resize(false, false, true, true)
        };
        let start_rect = if matches!(kind, RecDragKind::Resize(false, false, true, true))
            && !(p.0 >= rx - tol && p.0 <= rx + rw + tol && p.1 >= ry - tol && p.1 <= ry + rh + tol)
        {
            (
                p.0.clamp(0.0, (self.view_w - 16.0).max(0.0)),
                p.1.clamp(0.0, (self.view_h - 16.0).max(0.0)),
                1.0,
                1.0,
            )
        } else {
            prep.rect
        };
        prep.drag = Some(RecDragState {
            kind,
            start_pt: p,
            start_rect,
        });
        cx.notify();
    }

    /// 录屏准备态下移动鼠标：按拖动模式平移或等比缩放选区。
    fn prep_mouse_move(&mut self, p: (f32, f32), cx: &mut Context<Self>) {
        let Some(ref mut prep) = self.recording_prep else {
            return;
        };
        let Some(drag) = prep.drag else {
            // 未按住拖动时也要触发重绘，使鼠标离开边缘后光标样式实时恢复。
            cx.notify();
            return;
        };
        let dx = p.0 - drag.start_pt.0;
        let dy = p.1 - drag.start_pt.1;
        let (sx0, sy0, sw0, sh0) = drag.start_rect;
        let min_size = 32.0;

        match drag.kind {
            RecDragKind::Move => {
                let nx = (sx0 + dx).clamp(0.0, (self.view_w - sw0).max(0.0));
                let ny = (sy0 + dy).clamp(0.0, (self.view_h - sh0).max(0.0));
                prep.rect = (nx, ny, sw0, sh0);
            }
            RecDragKind::Resize(el, et, er, eb) => {
                let mut left = sx0;
                let mut top = sy0;
                let mut right = sx0 + sw0;
                let mut bottom = sy0 + sh0;

                if el {
                    left = (sx0 + dx).clamp(0.0, right - min_size);
                }
                if er {
                    right = (sx0 + sw0 + dx).clamp(left + min_size, self.view_w);
                }
                if et {
                    top = (sy0 + dy).clamp(0.0, bottom - min_size);
                }
                if eb {
                    bottom = (sy0 + sh0 + dy).clamp(top + min_size, self.view_h);
                }

                let mut nw = (right - left).max(min_size);
                let mut nh = (bottom - top).max(min_size);
                if let Some(ratio) = prep.ratio.ratio() {
                    if el || er {
                        nh = (nw / ratio).max(min_size);
                        if et {
                            top = (bottom - nh).max(0.0);
                            nh = bottom - top;
                            nw = nh * ratio;
                        } else if top + nh > self.view_h {
                            nh = self.view_h - top;
                            nw = nh * ratio;
                        }
                    } else {
                        nw = (nh * ratio).max(min_size);
                        if left + nw > self.view_w {
                            nw = self.view_w - left;
                            nh = nw / ratio;
                        }
                    }
                    if el && right - nw >= 0.0 {
                        left = right - nw;
                    }
                }
                prep.rect = (left, top, nw.max(min_size), nh.max(min_size));
            }
        }
        cx.notify();
    }

    /// 根据当前鼠标位置返回录屏准备态下的调整大小/平移光标。
    fn prep_cursor(&self) -> CursorStyle {
        let Some(ref prep) = self.recording_prep else {
            return CursorStyle::Crosshair;
        };
        if let Some(drag) = prep.drag {
            return match drag.kind {
                RecDragKind::Move => CursorStyle::PointingHand,
                RecDragKind::Resize(l, t, r, b) => resize_cursor(l, t, r, b),
            };
        }
        let Some(p) = self.pointer else {
            return CursorStyle::Arrow;
        };
        let (rx, ry, rw, rh) = prep.rect;
        let tol = 14.0;
        let in_y = p.1 >= ry - tol && p.1 <= ry + rh + tol;
        let in_x = p.0 >= rx - tol && p.0 <= rx + rw + tol;
        let edge_l = in_y && (p.0 - rx).abs() <= tol;
        let edge_r = in_y && (p.0 - (rx + rw)).abs() <= tol;
        let edge_t = in_x && (p.1 - ry).abs() <= tol;
        let edge_b = in_x && (p.1 - (ry + rh)).abs() <= tol;
        if edge_l || edge_r || edge_t || edge_b {
            resize_cursor(edge_l, edge_t, edge_r, edge_b)
        } else if p.0 >= rx && p.0 <= rx + rw && p.1 >= ry && p.1 <= ry + rh {
            CursorStyle::PointingHand
        } else {
            CursorStyle::Crosshair
        }
    }

    /// 确认开始录屏：关闭全部浮层，保存录屏偏好并启动后台推流编码。
    fn start_recording_from_prep(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prep) = self.recording_prep.take() else {
            return;
        };
        if self.session.is_finished() {
            return;
        }
        let (sx, sy) = self.scale();
        let (x, y, w, h) = prep.rect;
        // H.264 YUV420 要求宽高为偶数，向下取整并确保不越界。
        let px_x = (x * sx).round().clamp(0.0, self.img_w as f32 - 16.0) as u32;
        let px_y = (y * sy).round().clamp(0.0, self.img_h as f32 - 16.0) as u32;
        let px_w = (((w * sx).round() as u32).min(self.img_w - px_x) & !1).max(16);
        let px_h = (((h * sy).round() as u32).min(self.img_h - px_y) & !1).max(16);

        let format = prep.format;
        let fps = prep.fps;
        let system_audio = prep.system_audio;
        let mic_audio = prep.mic_audio;
        let show_cursor = prep.show_cursor;
        config::update(|cfg| {
            cfg.record.format = format.as_str().to_string();
            cfg.record.fps = fps;
            cfg.record.system_audio = system_audio;
            cfg.record.mic_audio = mic_audio;
            cfg.record.show_cursor = show_cursor;
        });

        let spec = record::RecordSpec {
            display_id: self.display_id,
            display_bounds: self.display_bounds,
            view_rect: prep.rect,
            crop_px: (px_x, px_y, px_w, px_h),
            border_px: (
                self.origin_px.0.round() as i32 + px_x as i32 - 3,
                self.origin_px.1.round() as i32 + px_y as i32 - 3,
                px_w as i32 + 6,
                px_h as i32 + 6,
            ),
            format,
            fps,
            system_audio,
            mic_audio,
            show_cursor,
            capture_data: cfg!(windows) && format == record::RecordFormat::Mp4 && prep.capture_data,
        };

        self.session.finish(Some(self.index), cx);
        let main = self.main.clone();
        window.remove_window();
        // 避免录制浮窗在截图浮层尚未销毁时被其遮挡或跟随隐藏。
        main.update(cx, |_, cx| {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(50))
                    .await;
                let _ = this.update(cx, |state, cx| {
                    state.capturing = false;
                    if let Err(err) = record::start_recording(spec, cx.entity(), cx) {
                        cap_log(&format!("录屏启动失败：{err}"));
                        let msg = tr_fmt("rec.failed", &[("msg", &err)]);
                        state.set_status(&msg, cx);
                        crate::toast::show_important(cx, msg);
                    }
                });
            })
            .detach();
        });
        cx.refresh_windows();
    }

    /// 共用两行准备面板：上排比例与尺寸预设，下排当前尺寸及模式对应操作。
    fn render_capture_prep_bar(
        &self,
        rect: (f32, f32, f32, f32),
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(ref prep) = self.recording_prep else {
            return div().id("rec-prep-bar-empty");
        };
        let p = palette();
        let (sx, sy) = self.scale();
        // 录屏要求偶数尺寸，长截图保留真实像素，显示值必须与实际裁剪一致。
        let dimensions = ((rect.2 * sx).round() as u32, (rect.3 * sy).round() as u32);
        let (phys_w, phys_h) = if self.long_capture {
            dimensions
        } else {
            ((dimensions.0 & !1).max(16), (dimensions.1 & !1).max(16))
        };
        let accent = if self.long_capture {
            0x0078D4
        } else {
            0xC92A2A
        };
        // 控件自身携带实际测量宽度，新增按钮无需修改另一份标签列表。
        let rem = window.rem_size().as_f32();
        let gap = rem * 0.25;
        let measure = |label: &str| {
            window
                .text_system()
                .shape_line(
                    label.to_owned().into(),
                    px(rem * 0.75),
                    &[rgpui::TextRun {
                        len: label.len(),
                        font: window.text_style().font(),
                        color: rgb(p.text).into(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    }],
                    None,
                )
                .width
                .as_f32()
        };
        let item = |label: String, element: Stateful<Div>, extra: f32| -> PrepBarItem {
            // 固定控件外宽，预留文字舍入误差，不允许 Flex 把按钮压出底板。
            let width = (measure(&label) + extra + 3.0).ceil();
            PrepBarItem {
                width,
                element: element
                    .w(px(width))
                    .flex_shrink_0()
                    .child(label)
                    .into_any_element(),
            }
        };
        let button = |id: rgpui::ElementId, active: bool| {
            div()
                .id(id)
                .px_2()
                .py_0p5()
                .rounded_sm()
                .text_xs()
                .cursor_pointer()
                .bg(rgb(if active { p.selected } else { p.card }))
                .text_color(rgb(if active { p.selected_text } else { p.muted }))
                .border_1()
                .border_color(rgb(p.border))
        };
        let mut presets = Vec::new();
        for preset in record::AspectPreset::ALL {
            presets.push(item(
                preset.label(),
                button(("rec-ratio", preset as usize).into(), prep.ratio == preset).on_click(
                    cx.listener(move |this, _, _, cx| {
                        let bounds = (this.view_w, this.view_h);
                        if let Some(ref mut pr) = this.recording_prep {
                            pr.ratio = preset;
                            if let Some(ratio) = preset.ratio() {
                                pr.rect = record::fit_rect_to_ratio(pr.rect, ratio, bounds);
                            }
                            cx.notify();
                        }
                    }),
                ),
                rem + 2.0,
            ));
        }
        for (idx, (label, tw, th)) in record::SIZE_PRESETS.iter().enumerate() {
            let (tw, th) = (*tw, *th);
            presets.push(item(
                (*label).to_owned(),
                button(("rec-size", idx).into(), false)
                    .hover(|s| s.bg(rgb(p.selected)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let scale = this.scale();
                        let bounds = (this.view_w, this.view_h);
                        if let Some(ref mut pr) = this.recording_prep {
                            pr.ratio = record::AspectPreset::Free;
                            pr.rect = record::fit_rect_to_size(pr.rect, (tw, th), scale, bounds);
                            cx.notify();
                        }
                    })),
                rem + 2.0,
            ));
        }
        presets.push(item(
            tr("rec.fullscreen"),
            button("rec-size-fullscreen".into(), false)
                .hover(|s| s.bg(rgb(p.selected)))
                .on_click(cx.listener(|this, _, _, cx| {
                    let bounds = (this.view_w, this.view_h);
                    if let Some(ref mut pr) = this.recording_prep {
                        pr.ratio = record::AspectPreset::Free;
                        pr.rect = (0.0, 0.0, bounds.0, bounds.1);
                        cx.notify();
                    }
                })),
            rem + 2.0,
        ));

        let mut details = vec![item(
            format!("{phys_w}×{phys_h}"),
            div()
                .id("rec-dimensions")
                .text_xs()
                .text_color(rgb(p.muted)),
            0.0,
        )];
        if !self.long_capture {
            details.push(item(
                prep.format.as_str().to_uppercase(),
                button("rec-fmt-btn".into(), false).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(ref mut pr) = this.recording_prep {
                        pr.format = match pr.format {
                            record::RecordFormat::Mp4 => record::RecordFormat::Gif,
                            record::RecordFormat::Gif => record::RecordFormat::Mp4,
                        };
                        if pr.format != record::RecordFormat::Mp4 {
                            pr.capture_data = false;
                        }
                        cx.notify();
                    }
                })),
                rem + 2.0,
            ));
            details.push(item(
                format!("{} fps", prep.fps),
                button("rec-fps-btn".into(), false).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(ref mut pr) = this.recording_prep {
                        pr.fps = match pr.fps {
                            15 => 30,
                            30 => 60,
                            _ => 15,
                        };
                        cx.notify();
                    }
                })),
                rem + 2.0,
            ));
            if cfg!(windows) && prep.format == record::RecordFormat::Mp4 {
                details.push(item(
                    tr("rec.data"),
                    button("rec-data-btn".into(), prep.capture_data).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(ref mut pr) = this.recording_prep {
                                pr.capture_data = !pr.capture_data;
                                cx.notify();
                            }
                        },
                    )),
                    rem + 2.0,
                ));
            }
        }
        let mut actions = Vec::new();
        if cfg!(windows) && !self.long_capture {
            actions.push(item(
                tr("rec.cursor"),
                button("rec-cursor-btn".into(), prep.show_cursor).on_click(cx.listener(
                    |this, _, _, cx| {
                        if let Some(ref mut pr) = this.recording_prep {
                            pr.show_cursor = !pr.show_cursor;
                            cx.notify();
                        }
                    },
                )),
                rem + 2.0,
            ));
            if prep.format == record::RecordFormat::Mp4 {
                actions.push(item(
                    tr("rec.sys_audio"),
                    button("rec-sys-audio".into(), prep.system_audio).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(ref mut pr) = this.recording_prep {
                                pr.system_audio = !pr.system_audio;
                                cx.notify();
                            }
                        },
                    )),
                    rem + 2.0,
                ));
                actions.push(item(
                    tr("rec.mic_audio"),
                    button("rec-mic-audio".into(), prep.mic_audio).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(ref mut pr) = this.recording_prep {
                                pr.mic_audio = !pr.mic_audio;
                                cx.notify();
                            }
                        },
                    )),
                    rem + 2.0,
                ));
            }
        }
        actions.push(item(
            tr("rec.cancel"),
            button("rec-cancel-btn".into(), false)
                .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))),
            rem + 2.0,
        ));
        actions.push(item(
            tr(if self.long_capture {
                "long.start"
            } else {
                "rec.start"
            }),
            button("rec-start-btn".into(), false)
                .px_3()
                .bg(rgb(accent))
                .text_color(rgb(0xFFFFFF))
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.long_capture {
                        if let Some(prep) = this.recording_prep.take() {
                            this.start_long(window, cx, prep.rect);
                        }
                    } else {
                        this.start_recording_from_prep(window, cx);
                    }
                })),
            rem * 1.5 + 2.0,
        ));

        let inner_padding = rem + 2.0;
        let preset_width = prep_row_width(&presets, gap);
        let detail_width = prep_row_width(&details, gap);
        let action_width = prep_row_width(&actions, gap);
        let bar_w = prep_panel_width(
            preset_width,
            detail_width,
            action_width,
            gap,
            inner_padding,
            self.view_w,
        );
        let inner_width = (bar_w - inner_padding).max(1.0);
        let row_h = (rem * 1.6 + 2.0).ceil();
        let mut rows = pack_prep_rows(presets, inner_width, gap, row_h);
        if detail_width + gap * 2.0 + action_width <= inner_width + 0.1 {
            rows.push(
                div()
                    .w_full()
                    .h(px(row_h))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(prep_row(details, gap, row_h))
                    .child(prep_row(actions, gap, row_h))
                    .into_any_element(),
            );
        } else {
            // 窄屏改为逐项换行；高度随内容增长，录制按钮始终在底板内。
            details.extend(actions);
            rows.extend(pack_prep_rows(details, inner_width, gap, row_h));
        }
        let row_gap = rem * 0.5;
        let bar_h = inner_padding
            + rows.len() as f32 * row_h
            + rows.len().saturating_sub(1) as f32 * row_gap;
        let bar_x =
            (rect.0 + (rect.2 - bar_w) * 0.5).clamp(8.0, (self.view_w - bar_w - 8.0).max(8.0));
        let bar_y = if rect.1 + rect.3 + bar_h + 12.0 <= self.view_h {
            rect.1 + rect.3 + 8.0
        } else {
            (rect.1 - bar_h - 8.0).max(8.0)
        }
        .min((self.view_h - bar_h - 8.0).max(8.0));

        div()
            .id("rec-prep-bar")
            .absolute()
            .left(px(bar_x))
            .top(px(bar_y))
            .w(px(bar_w))
            .p_2()
            .rounded_md()
            .bg(rgb(p.toolbar_bg))
            .border_1()
            .border_color(rgb(p.border))
            .text_color(rgb(p.text))
            .flex()
            .flex_col()
            .gap_2()
            // 阻止点击控制条穿透到底层画布触发重新框选。
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .children(rows)
    }

    /// 左键拖拽期间按 T：锁定当前选区，关闭浮层后后台识别并直接复制文字。
    fn recognize_selection(
        &mut self,
        rect: (f32, f32, f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.is_finished() {
            return;
        }
        let (x, y, w, h) = rect;
        let (sx, sy) = self.scale();
        let x0 = (x * sx).round().clamp(0.0, self.img_w as f32 - 1.0) as u32;
        let y0 = (y * sy).round().clamp(0.0, self.img_h as f32 - 1.0) as u32;
        let width = ((w * sx).round() as u32).clamp(1, self.img_w - x0);
        let height = ((h * sy).round() as u32).clamp(1, self.img_h - y0);
        let pixels = self.pixels.clone();
        // 先消费拖拽与本轮会话，防止 T 连发或之后松开左键又保存普通截图。
        self.anchor = None;
        self.current = None;
        self.session.finish(Some(self.index), cx);
        self.main.update(cx, |state, cx| {
            state.set_status(&tr("viewer.ocr_running"), cx);
            cx.spawn(async move |weak, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let image =
                            image::imageops::crop_imm(&*pixels, x0, y0, width, height).to_image();
                        ocr::recognize_image(&image)
                    })
                    .await;
                // 主窗口常驻托盘，浮层关闭后仍能接收结果；OCR 结束前阻止重复截图。
                let _ = weak.update(cx, |state, cx| {
                    state.capturing = false;
                    let important = !matches!(&result, Ok(text) if !text.is_empty());
                    let preview = result
                        .as_ref()
                        .ok()
                        .map(|text| crate::feedback::ocr_preview(text));
                    let message = match result {
                        Ok(text) if !text.is_empty() => {
                            cx.write_to_clipboard(rgpui::ClipboardItem::new_string(text));
                            crate::feedback::completed();
                            tr("ocr.text_copied")
                        }
                        Ok(_) => tr("viewer.ocr_empty"),
                        Err(error) => tr_fmt("viewer.ocr_fail", &[("error", &error.to_string())]),
                    };
                    state.set_status(&message, cx);
                    if important {
                        crate::toast::show_important(cx, message);
                    } else if !crate::feedback::dock_success(
                        "OCR",
                        preview
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&message),
                    ) {
                        // 未运行 Dock 时保留原设置；已交给 Dock 则不重复弹窗。
                        crate::toast::show(cx, message);
                    }
                });
            })
            .detach();
        });
        window.remove_window();
        cx.refresh_windows();
    }

    /// P 键只贴当前选区，立即释放截图浮层，后台裁剪并创建一次纹理。
    fn pin_selection(
        &mut self,
        rect: (f32, f32, f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.is_finished() {
            return;
        }
        let (x, y, w, h) = rect;
        let (sx, sy) = self.scale();
        let x0 = (x * sx).round().clamp(0.0, self.img_w as f32 - 1.0) as u32;
        let y0 = (y * sy).round().clamp(0.0, self.img_h as f32 - 1.0) as u32;
        let width = ((w * sx).round() as u32).clamp(1, self.img_w - x0);
        let height = ((h * sy).round() as u32).clamp(1, self.img_h - y0);
        let position = (self.origin_px.0 / sx + x, self.origin_px.1 / sy + y);
        let pixels = self.pixels.clone();
        self.anchor = None;
        self.current = None;
        self.session.finish(Some(self.index), cx);
        self.main.update(cx, |_, cx| {
            cx.spawn(async move |weak, cx| {
                let image = cx
                    .background_executor()
                    .spawn(async move {
                        crate::pin::PinImage::new(
                            image::imageops::crop_imm(&*pixels, x0, y0, width, height).to_image(),
                        )
                    })
                    .await;
                let _ = weak.update(cx, |state, cx| {
                    state.capturing = false;
                    if let Err(error) = crate::pin::open(image, Some(position), sx, cx) {
                        let message = tr_fmt("pin.failed", &[("error", &error)]);
                        state.set_status(&message, cx);
                        crate::toast::show_important(cx, message);
                    }
                });
            })
            .detach();
        });
        window.remove_window();
        cx.refresh_windows();
    }

    /// 从冻结首帧裁出选区，关闭所有浮层后启动持续滚动拼接。
    fn start_long(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        rect: (f32, f32, f32, f32),
    ) {
        if self.session.is_finished() {
            window.remove_window();
            return;
        }
        let (x, y, w, h) = rect;
        let (sx, sy) = self.scale();
        let cx0 = (x * sx).round().clamp(0.0, self.img_w as f32 - 1.0) as u32;
        let cy0 = (y * sy).round().clamp(0.0, self.img_h as f32 - 1.0) as u32;
        let cw = ((w * sx).round() as u32).clamp(1, self.img_w - cx0);
        let ch = ((h * sy).round() as u32).clamp(1, self.img_h - cy0);
        let initial = image::imageops::crop_imm(&*self.pixels, cx0, cy0, cw, ch).to_image();
        cap_log(&format!(
            "长截图选区确认：物理选区 ({cx0}, {cy0}, {cw}, {ch})，显示器 {:?}",
            self.display_id
        ));
        let left = (self.origin_px.0 + cx0 as f32).round() as i32;
        let top = (self.origin_px.1 + cy0 as f32).round() as i32;
        let spec = longshot::LongSpec {
            display_id: self.display_id,
            display_bounds: self.display_bounds,
            view_rect: rect,
            crop_px: (cx0, cy0, cw, ch),
            border_px: (left - 3, top - 3, cw as i32 + 6, ch as i32 + 6),
            initial,
        };
        let main = self.main.clone();
        self.session.finish(Some(self.index), cx);
        window.remove_window();
        main.clone().update(cx, |state, cx| {
            state.set_status(&tr("long.capturing"), cx);
            if let Err(error) = longshot::start(spec, main, cx) {
                state.capturing = false;
                let message = tr_fmt("long.failed", &[("error", &error)]);
                state.set_status(&message, cx);
                crate::toast::show_important(cx, message);
            }
        });
        cx.refresh_windows();
    }

    /// 完成选择：长截图进入准备态，普通截图裁剪首帧后交统一收尾。
    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>, rect: (f32, f32, f32, f32)) {
        self.sync_long_mode();
        if self.long_capture {
            self.enter_long_prep(rect, cx);
        } else {
            self.finish_selection(window, cx, rect, false, false);
        }
    }

    /// 按 B 键完成框选并强制打开标注编辑窗。
    fn finish_to_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        rect: (f32, f32, f32, f32),
    ) {
        self.finish_selection(window, cx, rect, false, true);
    }

    /// S 键显式保存；普通松手仍仅复制；B 键强制打开标注编辑窗。
    fn finish_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        rect: (f32, f32, f32, f32),
        save: bool,
        force_editor: bool,
    ) {
        // 本轮已在别的屏上收尾：这里只关自己，避免重复裁剪 / 重复保存。
        if self.session.is_finished() {
            window.remove_window();
            return;
        }
        let (x, y, w, h) = rect;
        // 换算到图片物理像素并钳制在图内。
        let (sx, sy) = self.scale();
        let cx0 = (x * sx).round().clamp(0.0, self.img_w as f32 - 1.0) as u32;
        let cy0 = (y * sy).round().clamp(0.0, self.img_h as f32 - 1.0) as u32;
        let cw = ((w * sx).round() as u32).clamp(1, self.img_w - cx0);
        let ch = ((h * sy).round() as u32).clamp(1, self.img_h - cy0);
        let pixels = self.pixels.clone();
        let main = self.main.clone();
        self.session.finish(Some(self.index), cx);
        // 立即移除浮层，裁剪、编码和剪贴板写入在后台完成，避免松手后画面卡住。
        main.update(cx, |_, cx| {
            cx.spawn(async move |weak, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let image =
                            image::imageops::crop_imm(&*pixels, cx0, cy0, cw, ch).to_image();
                        if save {
                            crate::app::save_capture(&image)
                        } else {
                            crate::app::prepare_capture(&image)
                        }
                    })
                    .await;
                let _ = weak.update(cx, |state, cx| {
                    state.capturing = false;
                    match result {
                        Ok(capture) => {
                            if save {
                                crate::app::finish_saved_capture(state, cx, capture);
                            } else {
                                let (preview, _) = finish_capture(state, cx, capture);
                                if force_editor && !state.open_editor {
                                    crate::viewer::open_viewer(cx.entity(), cx, preview);
                                }
                            }
                        }
                        Err(error) => {
                            state.set_status(&tr_fmt("cap.crop_fail", &[("error", &error)]), cx)
                        }
                    }
                });
            })
            .detach();
        });
        window.remove_window();
        cx.refresh_windows();
    }

    /// 取消本次截图：复位状态机并关闭本轮所有浮层。
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 本轮已在别处收尾：只关自己。
        if self.session.is_finished() {
            window.remove_window();
            return;
        }
        self.session.finish(Some(self.index), cx);
        let main = self.main.clone();
        main.update(cx, |state, cx| {
            state.capturing = false;
            state.set_status(&tr("cap.cancelled"), cx);
        });
        window.remove_window();
        // 同 finish：保证主窗口重画，不残留“截取中”灰按钮。
        cx.refresh_windows();
    }
}

/// 桌面全局物理矩形 → 本屏视图坐标矩形（只保留落在本屏内的部分）。
///
/// # 参数
/// - `rect`: 窗口在桌面物理坐标系中的矩形（左、上、右、下）。
/// - `origin_px`: 本屏在桌面物理坐标系中的原点。
/// - `scale`: 视图逻辑像素 → 图片物理像素的缩放比。
/// - `view`: 本屏视图的逻辑宽高。
///
/// # 返回
/// 裁剪到本屏范围内的视图矩形；完全不在本屏时返回 None。
fn view_rect_from_physical(
    rect: (i32, i32, i32, i32),
    origin_px: (f32, f32),
    scale: (f32, f32),
    view: (f32, f32),
) -> Option<(f32, f32, f32, f32)> {
    let (l, t, r, b) = rect;
    let sx = scale.0.max(f32::EPSILON);
    let sy = scale.1.max(f32::EPSILON);
    // 减去本屏原点再除以缩放比；跨屏窗口只保留落在本屏内的部分。
    let x0 = ((l as f32 - origin_px.0) / sx).max(0.0);
    let y0 = ((t as f32 - origin_px.1) / sy).max(0.0);
    let x1 = ((r as f32 - origin_px.0) / sx).min(view.0);
    let y1 = ((b as f32 - origin_px.1) / sy).min(view.1);
    if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
        return None;
    }
    Some((x0, y0, x1 - x0, y1 - y0))
}

/// 两点归一化为视图内矩形（起点终点任意顺序），退化时返回 None。
fn norm_rect(a: (f32, f32), b: (f32, f32), vw: f32, vh: f32) -> Option<(f32, f32, f32, f32)> {
    let x = a.0.min(b.0).clamp(0.0, vw);
    let y = a.1.min(b.1).clamp(0.0, vh);
    let w = (a.0 - b.0).abs().min(vw - x);
    let h = (a.1 - b.1).abs().min(vh - y);
    if w < 1.0 || h < 1.0 {
        return None;
    }
    Some((x, y, w, h))
}

/// 平移选区并限制在屏幕内，保留反向拖拽的起终点和原有宽高。
fn translate_selection(
    a: (f32, f32),
    b: (f32, f32),
    delta: (f32, f32),
    view: (f32, f32),
) -> ((f32, f32), (f32, f32)) {
    let dx = delta.0.clamp(-a.0.min(b.0), view.0 - a.0.max(b.0));
    let dy = delta.1.clamp(-a.1.min(b.1), view.1 - a.1.max(b.1));
    ((a.0 + dx, a.1 + dy), (b.0 + dx, b.1 + dy))
}

/// 分支选区统一规则：手动拖框优先，无有效拖框时采用已识别窗口。
fn branch_rect(
    selection: Option<(f32, f32, f32, f32)>,
    hovered: Option<(f32, f32, f32, f32)>,
) -> Option<(f32, f32, f32, f32)> {
    let valid = |rect: &(f32, f32, f32, f32)| rect.2 >= 5.0 && rect.3 >= 5.0;
    selection.filter(valid).or_else(|| hovered.filter(valid))
}

/// 框选内的单键命令，不吞掉用户的 Ctrl/Alt/系统键组合。
fn plain_key(key: &rgpui::Keystroke, name: &str) -> bool {
    key.key.eq_ignore_ascii_case(name)
        && !key.modifiers.control
        && !key.modifiers.alt
        && !key.modifiers.platform
}

/// T 只识别有效命令选区；拖框和悬停窗口均可，组合快捷键不触发。
fn ocr_command_rect(
    key: &rgpui::Keystroke,
    rect: Option<(f32, f32, f32, f32)>,
) -> Option<(f32, f32, f32, f32)> {
    if !plain_key(key, "t") {
        return None;
    }
    rect.filter(|(_, _, w, h)| *w >= 5.0 && *h >= 5.0)
}

impl Render for SelectView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_long_mode();
        // 薄遮罩：透出真实屏幕，用户能看清又能感知是截图态。
        let mask = rgba(0x00000059);
        let border_blue = rgb(0x0078D4);
        let sel = self.sel_rect();
        // 徽标显示图片物理像素尺寸（与裁剪结果一致）。
        let (sx, sy) = self.scale();
        // 按显示器缩放折算，描边保持一个物理像素。
        let (border_x, border_y) = (1.0 / sx, 1.0 / sy);
        let prep_rect = self.recording_prep.as_ref().map(|p| p.rect);
        let show = prep_rect
            .or(sel)
            .or_else(|| self.hover.as_ref().map(|(rect, _)| *rect));

        let mut root = div()
            .id("region-overlay")
            .size_full()
            .relative()
            // 底层：冻结的首帧全屏图（逻辑尺寸铺满窗口即 1:1 物理像素，
            // 鼠标坐标 × scale 即图片像素，无近似）。
            // 预解码同步源首帧立现；解码失败才回退路径异步加载（会闪一下）。
            .child(
                div().absolute().size_full().child(
                    img(self.frame_image.clone())
                        .w(px(self.view_w))
                        .h(px(self.view_h)),
                ),
            )
            // 根视图可聚焦，使 Esc 在浮层打开后立即可用。
            .cursor(if prep_rect.is_some() {
                self.prep_cursor()
            } else {
                CursorStyle::Crosshair
            })
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                // 拖拽拉框期间不因按键引发的瞬时 hover 抖动隐藏小卡片。
                if !*hovered && this.anchor.is_none() {
                    this.pointer = None;
                    cx.notify();
                }
            }))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if this.session.is_finished() {
                    return;
                }
                // 键盘输入仅由聚焦的截图浮层处理，不安装全局字母键监听。
                // 按键时同步光标，避免刚唤起后未移动鼠标导致 C/V 没有目标；窗口命中复用冻结快照。
                let pointer = window.mouse_position();
                let pointer = (pointer.x.as_f32(), pointer.y.as_f32());
                this.pointer = Some(pointer);
                if this.anchor.is_none() && this.recording_prep.is_none() {
                    this.update_hover(pointer, cx);
                }
                this.sync_long_mode();
                if plain_key(&ev.keystroke, &ev.keystroke.key)
                    && matches!(
                        ev.keystroke.key.as_str(),
                        "c" | "v" | "l" | "b" | "f" | "p" | "s" | "t" | "q" | "space" | "escape"
                    )
                {
                    cx.stop_propagation();
                }
                if ev.keystroke.key.as_str() == "escape" {
                    this.cancel(window, cx);
                } else if this.long_capture && this.recording_prep.is_none() {
                    // 长截图选区阶段只保留平移与全屏框选，其余截图动作继续走普通收尾会截错模式。
                    if ev.keystroke.key.as_str() == "space" {
                        this.space_held = true;
                    } else if plain_key(&ev.keystroke, "f") {
                        this.anchor = None;
                        this.current = None;
                        this.finish(window, cx, (0.0, 0.0, this.view_w, this.view_h));
                    }
                } else if this.recording_prep.is_none() && plain_key(&ev.keystroke, "l") {
                    // L 只由当前截图浮层接收，使用拖框或悬停窗口进入准备态。
                    if let Some(rect) = this.command_rect() {
                        this.enter_long_prep(rect, cx);
                        cx.refresh_windows();
                    }
                } else if this.recording_prep.is_some() {
                    if ev.keystroke.key.as_str() == "enter" && !this.long_capture {
                        this.start_recording_from_prep(window, cx);
                    } else if plain_key(&ev.keystroke, "f") {
                        // 录屏准备态下按 F 一键切到全屏录制范围。
                        let bounds = (this.view_w, this.view_h);
                        if let Some(ref mut pr) = this.recording_prep {
                            pr.ratio = record::AspectPreset::Free;
                            pr.rect = (0.0, 0.0, bounds.0, bounds.1);
                            cx.notify();
                        }
                    }
                } else if ev.keystroke.key.as_str() == "space" {
                    this.space_held = true;
                } else if plain_key(&ev.keystroke, "f") {
                    // 截图模式下按 F 一键截取当前显示器全屏。
                    this.anchor = None;
                    this.current = None;
                    this.finish(window, cx, (0.0, 0.0, this.view_w, this.view_h));
                } else if plain_key(&ev.keystroke, "b") {
                    // 按 B（Brush）选定当前区域或悬停窗口，直接打开标注编辑界面。
                    if let Some(rect) = this.command_rect() {
                        this.anchor = None;
                        this.current = None;
                        this.finish_to_editor(window, cx, rect);
                    }
                } else if plain_key(&ev.keystroke, "c") {
                    this.copy_color(window, cx);
                } else if plain_key(&ev.keystroke, "q") {
                    this.open_qr(window, cx);
                } else if plain_key(&ev.keystroke, "v") {
                    this.enter_recording_prep(cx);
                } else if plain_key(&ev.keystroke, "p") {
                    if let Some(rect) = this.command_rect() {
                        this.pin_selection(rect, window, cx);
                    }
                } else if plain_key(&ev.keystroke, "s") {
                    if let Some(rect) = this.command_rect() {
                        this.anchor = None;
                        this.current = None;
                        this.finish_selection(window, cx, rect, true, false);
                    }
                } else if let Some(rect) = ocr_command_rect(&ev.keystroke, this.command_rect()) {
                    this.recognize_selection(rect, window, cx);
                }
            }))
            .on_key_up(cx.listener(|this, ev: &KeyUpEvent, _, _| {
                if ev.keystroke.key.as_str() == "space" {
                    this.space_held = false;
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _window, cx| {
                    this.on_left_down(ev, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _window, cx| {
                this.on_mouse_move(ev, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.on_left_up(ev, window, cx);
                }),
            )
            // 拖出窗口松开时 `on_mouse_up` 可能收不到，兜底提交。
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.on_left_up(ev, window, cx);
                }),
            )
            // 右键任意处取消。
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _ev: &MouseDownEvent, window, cx| {
                    this.cancel(window, cx);
                }),
            );

        match show {
            None => {
                // 尚未框选：整屏薄遮罩。
                root = root.child(div().absolute().size_full().bg(mask));
            }
            Some((x, y, w, h)) => {
                // 选区外四条遮罩，选区内透出真实屏幕。
                root = root
                    .child(
                        div()
                            .absolute()
                            .left(px(0.))
                            .top(px(0.))
                            .w(px(self.view_w))
                            .h(px(y))
                            .bg(mask),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(0.))
                            .top(px(y + h))
                            .w(px(self.view_w))
                            .h(px(self.view_h - y - h))
                            .bg(mask),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(0.))
                            .top(px(y))
                            .w(px(x))
                            .h(px(h))
                            .bg(mask),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(x + w))
                            .top(px(y))
                            .w(px(self.view_w - x - w))
                            .h(px(h))
                            .bg(mask),
                    )
                    // 常规截图使用蓝色描边，录屏准备态改用红色描边提示可调录制框。
                    .child(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(y))
                            .w(px(w))
                            .h(px(border_y))
                            .bg(if prep_rect.is_some() {
                                rgb(0xE03131)
                            } else {
                                border_blue
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(y + h - border_y))
                            .w(px(w))
                            .h(px(border_y))
                            .bg(if prep_rect.is_some() {
                                rgb(0xE03131)
                            } else {
                                border_blue
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(y))
                            .w(px(border_x))
                            .h(px(h))
                            .bg(if prep_rect.is_some() {
                                rgb(0xE03131)
                            } else {
                                border_blue
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(x + w - border_x))
                            .top(px(y))
                            .w(px(border_x))
                            .h(px(h))
                            .bg(if prep_rect.is_some() {
                                rgb(0xE03131)
                            } else {
                                border_blue
                            }),
                    );
            }
        }
        if self.long_capture {
            root = root.child(
                div()
                    .absolute()
                    .left(px((self.view_w - 560.0).max(12.0) * 0.5))
                    .top(px(18.0))
                    .w(px(560.0_f32.min(self.view_w - 24.0).max(240.0)))
                    .px_3()
                    .py_2()
                    .rounded_sm()
                    .bg(rgba(0x151A22E8))
                    .border_1()
                    .border_color(rgb(0x0078D4))
                    .text_color(rgb(0xFFFFFF))
                    .text_sm()
                    .text_center()
                    .child(tr("long.select_hint")),
            );
        }
        // 录屏准备态：在选区四角与四边中点绘制拖拽手柄，并在外侧展示控制条。
        if let Some(rect) = prep_rect {
            let (rx, ry, rw, rh) = rect;
            let handles = [
                (rx, ry),
                (rx + rw * 0.5, ry),
                (rx + rw, ry),
                (rx, ry + rh * 0.5),
                (rx + rw, ry + rh * 0.5),
                (rx, ry + rh),
                (rx + rw * 0.5, ry + rh),
                (rx + rw, ry + rh),
            ];
            for (hx, hy) in handles {
                root = root.child(
                    div()
                        .absolute()
                        .left(px(hx - 4.0))
                        .top(px(hy - 4.0))
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded_sm()
                        .bg(rgb(0xFFFFFF))
                        .border_1()
                        .border_color(rgb(0xE03131)),
                );
            }
            root = root.child(self.render_capture_prep_bar(rect, window, cx));
        }
        // 提示点只加入渲染树，所有裁剪/取色/保存仍读取未修改的 self.pixels。
        if let Some(code) = self.selected_qr() {
            let x = (code.bounds[0] + code.bounds[2]) / (2.0 * sx);
            let y = (code.bounds[1] + code.bounds[3]) / (2.0 * sy);
            root = root.child(
                div()
                    .absolute()
                    .left(px(x - 10.0))
                    .top(px(y - 10.0))
                    .w(px(20.0))
                    .h(px(20.0))
                    .rounded_full()
                    .bg(rgba(0x0078D445))
                    .flex()
                    .items_center()
                    .justify_center()
                    // 仅保留小蓝点指示二维码位置，不额外绘制字母标签以免遮挡画面。
                    .child(
                        div()
                            .w(px(10.0))
                            .h(px(10.0))
                            .rounded_full()
                            .bg(rgb(0x0078D4))
                            .border_1()
                            .border_color(rgb(0xFFFFFF)),
                    ),
            );
        }
        if prep_rect.is_none()
            && let Some(pointer) = self.pointer
        {
            let sample = picker::pointer_pixel(pointer, (sx, sy), (self.img_w, self.img_h));
            let desktop = (
                (self.origin_px.0 + sample.0 as f32).round() as i32,
                (self.origin_px.1 + sample.1 as f32).round() as i32,
            );
            let dimensions =
                show.map(|(_, _, w, h)| ((w * sx).round() as u32, (h * sy).round() as u32));
            let (x, y) = picker::card_position(pointer, (self.view_w, self.view_h));
            root = root.child(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .child(picker::color_card(
                        &self.pixels,
                        sample,
                        desktop,
                        dimensions,
                    )),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    //! 浮层坐标换算单测：副屏原点偏移与跨屏裁剪（纯函数，不依赖窗口）。

    use super::*;

    #[test]
    fn prep_panel_expands_for_later_controls_and_respects_viewport() {
        let regular = prep_panel_width(480.0, 180.0, 230.0, 4.0, 18.0, 1920.0);
        let added = prep_panel_width(480.0, 250.0, 280.0, 4.0, 18.0, 1920.0);
        assert_eq!(regular, 498.0);
        assert_eq!(added, 556.0);
        assert_eq!(
            prep_panel_width(480.0, 250.0, 280.0, 4.0, 18.0, 400.0),
            384.0
        );
    }

    #[test]
    fn prep_rows_keep_every_control_when_wrapping() {
        let items = [62.0, 45.0, 52.0, 54.0, 64.0, 58.0, 50.0, 62.0];
        let counts = prep_line_counts(items, 180.0, 4.0);
        assert_eq!(counts.iter().sum::<usize>(), items.len());
        let mut offset = 0;
        for count in counts {
            let used = items[offset..offset + count].iter().sum::<f32>() + (count - 1) as f32 * 4.0;
            assert!(used <= 180.0);
            offset += count;
        }
    }

    /// 分支选区不依赖鼠标按住，且有效拖框始终优先于悬停窗口。
    #[test]
    fn command_region_prefers_drag_then_hover() {
        let hovered = Some((10.0, 20.0, 300.0, 200.0));
        let dragged = Some((40.0, 50.0, 100.0, 80.0));
        assert_eq!(branch_rect(None, hovered), hovered);
        assert_eq!(branch_rect(dragged, hovered), dragged);
        assert_eq!(branch_rect(Some((0.0, 0.0, 1.0, 1.0)), hovered), hovered);
        assert_eq!(branch_rect(None, None), None);
        assert_eq!(branch_rect(None, Some((0.0, 0.0, 0.0, 50.0))), None);
    }

    /// 全局 L 只切换当前会话，已结束的浮层不能再次接收请求。
    #[test]
    fn long_request_only_affects_active_overlay() {
        let session = OverlaySession::new();
        assert!(!session.long_requested.get());
        assert!(session.request_long());
        assert!(session.long_requested.get());
        session.finished.set(true);
        assert!(!session.request_long());
    }

    /// 平移时尺寸不变，反向框选及碰到屏幕四边都不能挤压或移出选区。
    #[test]
    fn move_selection_preserves_size_and_bounds() {
        let a = (60.0, 50.0);
        let b = (20.0, 10.0);
        assert_eq!(
            translate_selection(a, b, (5.0, 8.0), (100.0, 100.0)),
            ((65.0, 58.0), (25.0, 18.0))
        );
        assert_eq!(
            translate_selection(a, b, (-500.0, -500.0), (100.0, 100.0)),
            ((40.0, 40.0), (0.0, 0.0))
        );
        assert_eq!(
            translate_selection(a, b, (500.0, 500.0), (100.0, 100.0)),
            ((100.0, 100.0), (60.0, 60.0))
        );
    }

    /// C 只在无 Ctrl/Alt 的单键模式触发，不能覆盖常用复制快捷键。
    #[test]
    fn local_color_shortcut() {
        assert!(plain_key(&rgpui::Keystroke::parse("q").unwrap(), "q"));
        assert!(!plain_key(&rgpui::Keystroke::parse("ctrl-q").unwrap(), "q"));
        assert!(!plain_key(&rgpui::Keystroke::parse("alt-q").unwrap(), "q"));
        assert!(plain_key(&rgpui::Keystroke::parse("s").unwrap(), "s"));
        assert!(!plain_key(&rgpui::Keystroke::parse("ctrl-s").unwrap(), "s"));
        assert!(plain_key(&rgpui::Keystroke::parse("c").unwrap(), "c"));
        assert!(!plain_key(&rgpui::Keystroke::parse("ctrl-c").unwrap(), "c"));
        assert!(!plain_key(&rgpui::Keystroke::parse("alt-c").unwrap(), "c"));
        assert!(!plain_key(&rgpui::Keystroke::parse("t").unwrap(), "c"));
    }

    /// 拖框加 T 才识别，松手后无选区、极小框和其他组合键不能误触。
    #[test]
    fn drag_t_trigger() {
        let rect = Some((10.0, 20.0, 100.0, 30.0));
        let key = rgpui::Keystroke::parse("t").unwrap();
        assert_eq!(ocr_command_rect(&key, rect), rect);
        assert_eq!(ocr_command_rect(&key, None), None);
        assert_eq!(ocr_command_rect(&key, Some((0.0, 0.0, 2.0, 10.0))), None);
        for value in ["ctrl-t", "alt-t", "r"] {
            assert_eq!(
                ocr_command_rect(&rgpui::Keystroke::parse(value).unwrap(), rect),
                None
            );
        }
    }

    /// 副屏窗口：减去屏物理原点后换算到本屏视图坐标。
    #[test]
    fn secondary_origin_offset() {
        let rect = view_rect_from_physical(
            (3470, 66, 5065, 996),
            (3440.0, 0.0),
            (1.0, 1.0),
            (1920.0, 1080.0),
        );
        assert_eq!(rect, Some((30.0, 66.0, 1595.0, 930.0)));
    }

    /// 主屏 125% 缩放：物理矩形按缩放比换回逻辑视图坐标。
    #[test]
    fn primary_scaled_rect() {
        let rect = view_rect_from_physical(
            (151, 160, 1650, 930),
            (0.0, 0.0),
            (1.25, 1.25),
            (2752.0, 1152.0),
        );
        let (x, y, w, h) = rect.expect("主屏窗口应命中");
        assert!((x - 120.8).abs() < 0.01);
        assert!((y - 128.0).abs() < 0.01);
        assert!((w - 1199.2).abs() < 0.01);
        assert!((h - 616.0).abs() < 0.01);
    }

    /// 跨屏窗口裁剪到本屏范围；完全在屏外的窗口不产生高亮。
    #[test]
    fn cross_display_clamp() {
        let view = (1920.0, 1080.0);
        assert_eq!(
            view_rect_from_physical((3300, 100, 3800, 500), (3440.0, 0.0), (1.0, 1.0), view),
            Some((0.0, 100.0, 360.0, 400.0))
        );
        assert_eq!(
            view_rect_from_physical((100, 100, 500, 500), (3440.0, 0.0), (1.0, 1.0), view),
            None
        );
    }
}
