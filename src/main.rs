//! 应用入口模块：初始化 rgpui，挂载主窗口、托盘与全局截图热键。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod autostart;
mod capture;
#[cfg(windows)]
mod capture_request;
mod cli;
mod config;
mod export;
mod feedback;
mod hotkey;
mod i18n;
mod longshot;
mod ocr;
mod overlay;
mod picker;
mod pin;
mod qr;
mod record;
mod shapes;
mod toast;
mod tray;
mod viewer;
mod window;

use std::{cell::RefCell, rc::Rc};

use rgpui::{App, Bounds, Entity, WindowHandle, prelude::*, px, size};
use rgpui_platform::application;

use crate::{app::RivixApp, hotkey::HotkeyKind};

// 检查器全局动作：F12 开关右侧 inspector 面板。
// 仅调试构建（或显式 --features inspector）编译，release 默认剥离。
#[cfg(any(feature = "inspector", debug_assertions))]
use rgpui::actions;
#[cfg(any(feature = "inspector", debug_assertions))]
actions!(inspector, [ToggleInspector]);

/// 程序入口：带截图参数走命令行（截图后退出），无参数进图形界面。
fn main() {
    // OCR 子进程必须在 UI 初始化和单例守卫之前分发。
    #[cfg(windows)]
    if let Some(code) = ocr::dispatch_internal_ocr() {
        std::process::exit(code);
    }
    // CLI 早分发：不进 rgpui 事件循环，也不受单例守卫限制（允许与托盘进程并存）。
    #[cfg(windows)]
    let capture_ui = capture_request::is_invocation(std::env::args_os().skip(1));
    #[cfg(not(windows))]
    let capture_ui = false;
    #[cfg(windows)]
    let edit_ui = capture_request::edit_invocation(std::env::args_os().skip(1));
    #[cfg(not(windows))]
    let edit_ui: Option<std::path::PathBuf> = None;
    if !capture_ui && edit_ui.is_none() && cli::is_cli_invocation() {
        std::process::exit(cli::run_cli());
    }
    // 单例守卫：已有实例在跑（托盘常驻）则直接退出，避免热键冲突与重复托盘图标。
    // 守卫必须存活整个进程期，故意泄漏持有到进程结束。
    let Ok(_guard) = rgpui::SingleInstance::acquire("rivix") else {
        #[cfg(windows)]
        if capture_ui && let Err(error) = capture_request::publish() {
            eprintln!("Rivix capture request failed: {error}");
            std::process::exit(2);
        }
        #[cfg(windows)]
        if let Some(path) = edit_ui
            && let Err(error) = capture_request::publish_edit(&path)
        {
            eprintln!("Rivix edit request failed: {error}");
            std::process::exit(2);
        }
        return;
    };
    std::mem::forget(_guard);
    application().run(move |cx: &mut App| {
        // 初始化主题与内置组件（HotkeyInput / Input 等依赖它）。
        rgpui::init_all(cx);
        app::apply_theme(cx);
        // 静态缓存不会自动析构，正常退出时显式回收 OCR 子进程与显存。
        cx.on_app_quit(|cx| {
            cx.background_executor().spawn(async {
                ocr::shutdown();
            })
        })
        .detach();
        // 语言初始化必须在建窗前：窗口标题与状态文案都走词表。
        i18n::init();

        // 启用默认 inspector 面板，F12 开关。
        // 与 rgpui 库侧保持同条件编译：release 默认无检查器代码、零成本。
        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            cx.enable_default_inspector();
            cx.on_global_action(ToggleInspector, Some("f12"), |window, cx| {
                window.toggle_inspector(cx);
            });
        }

        // 读取用户保存的热键（区域 / 全屏 / 取色 / 长截图各一个），首次运行使用默认值。
        let region_hotkey = hotkey::load_hotkey_string(HotkeyKind::Region);
        let full_hotkey = hotkey::load_hotkey_string(HotkeyKind::Full);
        let picker_hotkey = hotkey::load_hotkey_string(HotkeyKind::Picker);
        let long_hotkey = hotkey::load_hotkey_string(HotkeyKind::Long);

        // 主窗口实体需要在构建闭包外使用，用容器带出来。
        let main_cell: Rc<RefCell<Option<Entity<RivixApp>>>> = Rc::new(RefCell::new(None));
        let main_cell_for_build = main_cell.clone();
        let region_for_build = region_hotkey.clone();
        let full_for_build = full_hotkey.clone();
        let picker_for_build = picker_hotkey.clone();
        // 融合式自定义标题栏，800x580 现代设置中心窗口。
        let bounds = Bounds::centered(None, size(px(800.), px(580.)), cx);
        let opened = cx.open_window(
            rgpui::WindowOptions {
                window_bounds: Some(rgpui::WindowBounds::Windowed(bounds)),
                titlebar: Some(rgpui::TitlebarOptions {
                    title: Some(i18n::tr("app.window_title").into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                // 设置窗口平时不需要显示：启动即隐藏到托盘，
                // 用户经托盘菜单 / 图标点击再打开，快捷键截图不受影响。
                show: false,
                focus: false,
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| {
                    RivixApp::new(
                        window,
                        cx,
                        region_for_build,
                        full_for_build,
                        picker_for_build,
                    )
                });
                *main_cell_for_build.borrow_mut() = Some(view.clone());
                // 系统外观变化时更新托盘线条颜色，不改应用已确认的深色配色。
                view.update(cx, |_, cx| {
                    cx.observe_window_appearance(window, |_, _, cx| tray::refresh_icon(cx))
                        .detach();
                });
                // 关闭按钮只隐藏到托盘，不退出进程（退出走托盘菜单）。
                window.on_window_should_close(cx, |window, _| {
                    window.hide_window();
                    false
                });
                view
            },
        );
        // 建窗失败属于环境级故障（无显示服务 / 资源耗尽）：没有主窗口就挂不了托盘与热键，
        // 打印原因后让事件循环自行结束，不用 expect 把用户砸进崩溃弹窗。
        let main_win: WindowHandle<RivixApp> = match opened {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("打开 Rivix 主窗口失败：{error}");
                return;
            }
        };
        // 建窗闭包同步执行，正常路径下必有实体；取不到同样按环境故障退出。
        let Some(main) = main_cell.borrow().clone() else {
            eprintln!("Rivix 主视图未初始化，放弃启动");
            return;
        };

        // 托盘常驻：截图入口与退出都走这里。
        tray::setup_tray(cx, main_win, main.clone());

        // 区域 / 全屏 / 取色可注册全局热键；长截图旧配置由热键模块强制停用。
        // 全部成功才报组合状态，任一失败展示全部错误（成功的不受影响）。
        let region_result = hotkey::apply_global_hotkey(cx, HotkeyKind::Region, &region_hotkey);
        let full_result = hotkey::apply_global_hotkey(cx, HotkeyKind::Full, &full_hotkey);
        let picker_result = hotkey::apply_global_hotkey(cx, HotkeyKind::Picker, &picker_hotkey);
        let long_result = hotkey::apply_global_hotkey(cx, HotkeyKind::Long, &long_hotkey);
        let mut boot_errors = Vec::new();
        for result in [&region_result, &full_result, &picker_result, &long_result] {
            if let Err(error) = result {
                boot_errors.push(error.clone());
            }
        }
        if !boot_errors.is_empty() {
            let err_msg = boot_errors.join("; ");
            main.update(cx, |view, cx| view.set_status(&err_msg, cx));
        }
        // Keep the main window hidden; use the exact same action as the region hotkey.
        #[cfg(windows)]
        if let Ok(marker) = capture_request::request_path() {
            let ipc_main = main.clone();
            cx.spawn(async move |cx| {
                let mut capture_on_start = capture_ui;
                let mut edit_on_start = edit_ui;
                let edit_marker = capture_request::edit_request_path().ok();
                let watcher = marker
                    .parent()
                    .and_then(capture_request::RequestWatcher::new)
                    .map(std::sync::Arc::new);
                loop {
                    // 同一常驻实例复用现有标注窗口，无需二次选择文件。
                    let edit = edit_on_start.take().or_else(|| {
                        edit_marker
                            .as_ref()
                            .and_then(|p| capture_request::take_edit(p).ok().flatten())
                    });
                    if let Some(path) = edit {
                        cx.update(|cx| {
                            if let Some(preview) = viewer::preview_from_path(&path) {
                                viewer::open_viewer_in_app(ipc_main.clone(), cx, preview);
                            } else {
                                toast::show_important(cx, i18n::tr("image.invalid"));
                            }
                        });
                    }
                    let requested = capture_request::take(&marker).unwrap_or(false);
                    if std::mem::take(&mut capture_on_start) || requested {
                        cx.update(|cx| {
                            tray::trigger_capture(cx, main_win, ipc_main.clone(), false)
                        });
                    }
                    if let Some(w) = watcher.clone() {
                        // 由系统命名事件 + 目录变更通知即时唤醒，5 秒兜底防漏信号。
                        cx.background_executor()
                            .spawn(async move {
                                w.wait(std::time::Duration::from_secs(5));
                            })
                            .await;
                    } else {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(150))
                            .await;
                    }
                }
            })
            .detach();
        }
        cx.on_global_hotkey(move |id, cx| {
            crate::capture::cap_log(&format!("全局热键触发：{id}"));
            // 按编号分发截图种类或停止录屏，其他全局热键（若有）忽略。
            if id == record::STOP_HOTKEY_SHIFT_ESC_ID {
                record::stop_active();
            } else if id == HotkeyKind::Region.id() {
                tray::trigger_capture(cx, main_win, main.clone(), false);
            } else if id == HotkeyKind::Full.id() {
                tray::trigger_capture(cx, main_win, main.clone(), true);
            } else if id == HotkeyKind::Picker.id() {
                tray::trigger_picker(cx, main_win, main.clone());
            } else if id == longshot::FINISH_HOTKEY_ID {
                longshot::finish_active();
            } else if id == longshot::CANCEL_HOTKEY_ID {
                longshot::cancel_active();
            } else if id == HotkeyKind::Long.id() {
                tray::trigger_long(cx, main_win, main.clone());
            }
        });

        // 启动只驻留托盘；应用级激活会在 Windows 上重新显示隐藏的设置窗口。
    });
}
