use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{
    AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowDecorations,
    WindowOptions, px, size,
};
use pico_gui::i18n::{TextKey, tr};
use pico_gui::ipc_client::{ControlClientConfig, ControlIpcClient};
use pico_gui::lifecycle::{
    ENV_GUI_INITIAL_PAGE, ENV_GUI_SMOKE_EXIT_MS, ENV_GUI_WINDOW_HEIGHT, ENV_GUI_WINDOW_WIDTH,
    EXIT_CODE_ERROR, EXIT_CODE_OK, GuiLaunchConfig, GuiLockError, MIN_WINDOW_HEIGHT_PX,
    MIN_WINDOW_WIDTH_PX, acquire_gui_instance_lock, parse_smoke_exit_ms_env,
    resolve_initial_route_full_env, resolve_initial_window_size,
};
use pico_gui::ui::ControlPanelView;

fn main() -> ExitCode {
    tracing_subscriber::fmt::init();

    let launch_cfg = match GuiLaunchConfig::parse_from_args(std::env::args()) {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::error!(%err, "failed to parse command-line arguments");
            return ExitCode::from(EXIT_CODE_ERROR);
        }
    };

    let paths = match launch_cfg.resolve_runtime_paths() {
        Ok(p) => p,
        Err(err) => {
            tracing::error!(
                ?err,
                "failed to resolve runtime directory from XDG_RUNTIME_DIR / PICO_RS_RUNTIME_DIR"
            );
            return ExitCode::from(EXIT_CODE_ERROR);
        }
    };

    let gui_guard = match acquire_gui_instance_lock(&paths) {
        Ok(guard) => guard,
        Err(GuiLockError::AlreadyRunning { path }) => {
            tracing::info!(
                ?path,
                "another pico-gui window is already running; exiting quietly"
            );
            return GuiLockError::AlreadyRunning { path }.exit_code();
        }
        Err(err) => {
            tracing::error!(%err, "failed to acquire gui.lock single-instance lock");
            return err.exit_code();
        }
    };
    tracing::info!(
        pid = gui_guard.holder_pid(),
        lock = %gui_guard.lock_path().display(),
        "pico-gui single-instance lock acquired"
    );

    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("pico-gui-ipc")
        .build()
    {
        Ok(rt) => Arc::new(rt),
        Err(err) => {
            tracing::error!(%err, "failed to initialize async IPC runtime");
            return ExitCode::from(EXIT_CODE_ERROR);
        }
    };

    let client_cfg = ControlClientConfig::new(paths.gui_socket());
    let (ipc_handle, log_rx) = {
        let _enter = tokio_rt.enter();
        ControlIpcClient::spawn(client_cfg)
    };

    let detached_once = Arc::new(AtomicBool::new(false));
    let allow_close_now = Arc::new(AtomicBool::new(false));
    let shutdown_requested = Arc::new(AtomicBool::new(false));

    let detach_on_close_ipc = ipc_handle.clone();
    let detach_on_close_rt = Arc::clone(&tokio_rt);
    let detach_on_close_flag = Arc::clone(&detached_once);
    let shutdown_on_close_flag = Arc::clone(&shutdown_requested);

    let detach_on_exit_ipc = ipc_handle.clone();
    let detach_on_exit_rt = Arc::clone(&tokio_rt);
    let detach_on_exit_flag = Arc::clone(&detached_once);
    let allow_close_for_smoke = Arc::clone(&allow_close_now);

    let raw_smoke_exit = std::env::var(ENV_GUI_SMOKE_EXIT_MS).ok();
    let smoke_exit_ms = parse_smoke_exit_ms_env(raw_smoke_exit.as_deref());
    let enable_startup_autostart = smoke_exit_ms.is_none();
    let raw_initial_page = std::env::var(ENV_GUI_INITIAL_PAGE).ok();
    let initial_route = resolve_initial_route_full_env(raw_initial_page.as_deref());
    let raw_width = std::env::var(ENV_GUI_WINDOW_WIDTH).ok();
    let raw_height = std::env::var(ENV_GUI_WINDOW_HEIGHT).ok();
    let (initial_width, initial_height) =
        resolve_initial_window_size(raw_width.as_deref(), raw_height.as_deref());

    let ipc_for_app = ipc_handle.clone();
    let paths_for_app = paths.clone();
    let rt_for_app = Arc::clone(&tokio_rt);
    let allow_close_for_app = Arc::clone(&allow_close_now);
    let shutdown_for_app = Arc::clone(&shutdown_requested);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // 默认启用原生 Windows 浅色白卡主题
            Theme::change(ThemeMode::Light, None, cx);

            let ipc_for_window = ipc_for_app.clone();
            let paths_for_window = paths_for_app.clone();
            let rt_for_window = Arc::clone(&rt_for_app);
            let allow_close_for_window = Arc::clone(&allow_close_for_app);
            let shutdown_for_window = Arc::clone(&shutdown_for_app);
            let mut log_rx_slot = Some(log_rx);

            let initial_locale = ipc_for_window
                .latest_state()
                .state
                .ui_language
                .resolve_system();
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(initial_width), px(initial_height)),
                    cx,
                ))),
                window_min_size: Some(size(px(MIN_WINDOW_WIDTH_PX), px(MIN_WINDOW_HEIGHT_PX))),
                is_resizable: true,
                is_minimizable: true,
                app_id: Some("pico-rs-gui".into()),
                window_decorations: Some(WindowDecorations::Client),
                app_owns_titlebar_drag: true,
                titlebar: Some(TitlebarOptions {
                    title: Some(tr(initial_locale, TextKey::AppTitle).into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                ..WindowOptions::default()
            };

            cx.on_window_closed({
                let ipc = detach_on_close_ipc.clone();
                let rt = Arc::clone(&detach_on_close_rt);
                let flag = Arc::clone(&detach_on_close_flag);
                let shutdown_flag = Arc::clone(&shutdown_on_close_flag);
                move |cx, _| {
                    if cx.windows().is_empty() {
                        if !shutdown_flag.load(Ordering::Acquire) {
                            send_detach_once(&ipc, &rt, &flag);
                        }
                        cx.quit();
                    }
                }
            })
            .detach();

            let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
                let rx = log_rx_slot
                    .take()
                    .expect("control panel main window initializes log receiver only once");
                let view = cx.new(|cx| {
                    let mut panel = ControlPanelView::new(
                        ipc_for_window,
                        rx,
                        paths_for_window,
                        rt_for_window,
                        Arc::clone(&allow_close_for_window),
                        Arc::clone(&shutdown_for_window),
                        enable_startup_autostart,
                        window,
                        cx,
                    );
                    if let Some(route) = initial_route {
                        panel.switch_page(route.page, cx);
                        if let Some(settings_sub) = route.settings_sub_tab {
                            panel.switch_settings_sub_tab(settings_sub, cx);
                        }
                        if let Some(diag_sub) = route.diag_sub_tab {
                            panel.switch_diag_sub_tab(diag_sub, cx);
                        }
                        if route.expand_caps_matrix {
                            panel.capabilities_matrix_expanded = true;
                        }
                    }
                    panel
                });

                let view_for_close = view.clone();
                window.on_window_should_close(cx, move |window, cx| {
                    view_for_close
                        .update(cx, |panel, cx| panel.handle_window_should_close(window, cx))
                });

                view
            });

            if let Some(delay_ms) = smoke_exit_ms {
                cx.spawn(async move |cx| {
                    let _ = open_task.await;
                    cx.background_executor()
                        .timer(Duration::from_millis(delay_ms))
                        .await;
                    cx.update(|cx| {
                        allow_close_for_smoke.store(true, Ordering::Release);
                        send_detach_once(
                            &detach_on_exit_ipc,
                            &detach_on_exit_rt,
                            &detach_on_exit_flag,
                        );
                        cx.quit();
                    });
                })
                .detach();
            } else {
                open_task.detach_and_log_err(cx);
            }
        });

    if !shutdown_requested.load(Ordering::Acquire) {
        send_detach_once(&ipc_handle, &tokio_rt, &detached_once);
    }
    drop(gui_guard);
    ExitCode::from(EXIT_CODE_OK)
}

fn send_detach_once(
    ipc: &pico_gui::ipc_client::ControlIpcHandle,
    rt: &tokio::runtime::Runtime,
    flag: &AtomicBool,
) {
    if !flag.swap(true, Ordering::AcqRel) {
        rt.block_on(async {
            ipc.detach(Some(Duration::from_millis(250))).await;
        });
    }
}
