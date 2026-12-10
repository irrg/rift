//! Running Rift inside another app's process (marmot), on the host's main loop.
//!
//! The same startup as `bin/rift.rs`, minus argument parsing, the main loop and
//! Rift's own UI. The host keeps talking to Rift through the usual mach IPC
//! (`rift_client`), which works in-process too.
//!
//! The host must also call [`handle_recovery_arg`] first thing in `main`: Rift's
//! crash-recovery helper re-runs the current executable with `--recover-windows`.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use objc2::MainThreadMarker;
use objc2_application_services::AXUIElement;
use tokio::join;

use crate::actor::config::ConfigActor;
use crate::actor::config_watcher::ConfigWatcher;
use crate::actor::input::Input;
use crate::actor::menu_bar::Menu;
use crate::actor::mission_control::MissionControlActor;
use crate::actor::mission_control_observer::NativeMissionControl;
use crate::actor::notification_center::NotificationCenter;
use crate::actor::process::ProcessActor;
use crate::actor::reactor::{self, Reactor};
use crate::actor::spaces::SpacesActor;
use crate::actor::stack_line::StackLine;
use crate::actor::window_notify as window_notify_actor;
use crate::actor::wm_controller::{self, WmController};
use crate::common::config::{Config, config_file, restore_file};
use crate::ipc;
use crate::layout_engine::LayoutEngine;
use crate::model::tx_store::WindowTxStore;
use crate::sys::executor::Executor;
use crate::sys::mach::init_window_sub_level_server_port;
use crate::sys::screen::{CoordinateConverter, displays_have_separate_spaces};
use crate::sys::skylight::{
    CGEnableEventStateCombining, CGSEventType, CGSetLocalEventsSuppressionInterval, KnownCGSEvent,
    SLSWindowManagementBridgeSetDelegate,
};

pub struct Options {
    /// Rift's config file; `None` for `~/.config/rift/config.toml` (or defaults).
    pub config: Option<PathBuf>,
    /// Start with every space unmanaged: Rift watches but moves nothing until
    /// `toggle_spaces_activated`. Overrides the config file's setting.
    pub default_disable: bool,
    /// Rift's menu bar item.
    pub menu_bar: bool,
    /// Rift's own Mission Control view, when its config enables it.
    pub mission_control: bool,
    /// Rift's stack indicator overlays.
    pub stack_line: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            config: None,
            default_disable: true,
            menu_bar: false,
            mission_control: false,
            stack_line: true,
        }
    }
}

/// If this process was started as Rift's recovery helper, recover and exit.
pub fn handle_recovery_arg() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--recover-windows") {
        let pid = args.next().and_then(|p| p.parse().ok()).expect("--recover-windows <pid>");
        crate::sys::window_recovery::run(pid).expect("window recovery failed");
        std::process::exit(0);
    }
}

async fn supervise(name: &'static str, fut: impl Future<Output = ()>) {
    fut.await;
    panic!("{name} exited");
}

fn spawn_supervised<F: Future<Output = ()> + 'static>(
    name: &'static str,
    task: impl FnOnce() -> F + Send + 'static,
) {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || Executor::run(supervise(name, task())))
        .unwrap_or_else(|error| panic!("failed to spawn {name} thread: {error}"));
}

/// Starts Rift's actors. Call on the main thread from inside the host's
/// running app (AppKit already set up). Needs Accessibility permission already
/// granted: this does not prompt or wait.
pub fn start(mtm: MainThreadMarker, opts: Options) -> Result<(), String> {
    // Rift's usual logging when the host's environment asks (RUST_LOG=...).
    if std::env::var_os("RUST_LOG").is_some() {
        crate::common::log::init_logging();
    }
    if !crate::sys::accessibility::ax_is_trusted() {
        // Shows the system prompt; the host retries after the user grants it.
        #[allow(unused_unsafe)]
        unsafe {
            crate::sys::accessibility::prompt_ax_trust_dialog()
        };
        return Err("Accessibility permission is not granted yet".into());
    }
    if !displays_have_separate_spaces() {
        return Err("\"Displays have separate Spaces\" is off; turn it on in System Settings > \
Desktop & Dock"
            .into());
    }

    unsafe { SLSWindowManagementBridgeSetDelegate(std::ptr::null_mut()) };
    init_window_sub_level_server_port();
    crate::sys::hotkey::refresh_virtual_keymap(mtm);

    let config_path = opts.config.clone().unwrap_or_else(config_file);
    let mut config = match Config::read(&config_path) {
        Ok(config) => config,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Config::default()
        }
        Err(error) => return Err(format!("cannot read {}: {error}", config_path.display())),
    };
    let issues = config.validate();
    if !issues.is_empty() {
        let issues: Vec<String> = issues.into_iter().map(|i| i.to_string()).collect();
        return Err(format!("invalid {}: {}", config_path.display(), issues.join("; ")));
    }
    // The host decides (Rift's own default leaves new spaces unmanaged).
    config.settings.default_disable = opts.default_disable;
    let startup_commands = config.settings.run_on_start.clone();

    let (broadcast_tx, broadcast_rx) = crate::actor::channel();
    let mut layout = LayoutEngine::new(&config.virtual_workspaces, &config.settings.layout);
    layout
        .finish_loading(&config.virtual_workspaces, &config.settings.layout)
        .map_err(|e| format!("cannot apply workspace settings: {e}"))?;
    let (input_tx, input_rx) = crate::actor::channel();
    let (menu_tx, menu_rx) = crate::actor::channel();
    let (stack_line_tx, stack_line_rx) = crate::actor::channel();
    let (wnd_tx, wnd_rx) = crate::actor::channel();
    let window_tx_store = WindowTxStore::new();
    let native_motion_active: Arc<std::sync::atomic::AtomicBool> = Default::default();
    let (reactor, startup_ready) = Reactor::spawn(
        config.clone(),
        layout,
        reactor::Record::new(None),
        input_tx.clone(),
        broadcast_tx.clone(),
        menu_tx.clone(),
        stack_line_tx.clone(),
        Some((wnd_tx.clone(), window_tx_store.clone())),
        false,
        native_motion_active.clone(),
    );
    let events_tx = reactor.sender();

    let config_tx = ConfigActor::spawn_with_path(
        config.clone(),
        events_tx.clone(),
        broadcast_tx.clone(),
        config_path.clone(),
    );
    ConfigWatcher::spawn(config_tx.clone(), config_path.clone());

    let server_state = ipc::run_mach_server(reactor.clone(), config_tx.clone())?;

    // Puts parked (off-screen) windows back if this process dies.
    let recovery = crate::sys::window_recovery::start()
        .map_err(|e| format!("cannot start window recovery: {e}"))?;
    std::mem::forget(recovery);

    let server_state_for_bridge = server_state.clone();
    std::thread::spawn(move || {
        let mut rx = broadcast_rx;
        while let Some((_span, event)) = rx.blocking_recv() {
            server_state_for_bridge.publish(event);
        }
    });

    let actor_config = Arc::new(config.clone());
    let wm_config = wm_controller::Config {
        restore_file: restore_file(),
        config: actor_config.clone(),
    };
    let mc_channel = opts
        .mission_control
        .then(|| crate::actor::mission_control::channel_if_enabled(&config.settings.ui.mission_control))
        .flatten();
    let mc_tx = mc_channel.as_ref().map(|(tx, _)| tx.clone());
    let (mc_native_tx, mc_native_rx) = crate::actor::channel();
    let (wm_controller, wm_controller_sender) = WmController::new(
        wm_config,
        config_tx.clone(),
        events_tx.clone(),
        input_tx.clone(),
        stack_line_tx.clone(),
        mc_tx.clone(),
        Some(window_tx_store.clone()),
    );

    let (spaces_actor, spaces_tx) =
        SpacesActor::new(events_tx.clone(), wm_controller_sender.clone());
    events_tx.send(reactor::Event::RegisterSenders {
        wm: wm_controller_sender.clone(),
        spaces: spaces_tx.clone(),
        topology_guard: spaces_actor.topology_guard(),
    });
    let wn_actor = window_notify_actor::WindowNotify::new(
        events_tx.clone(),
        spaces_tx.clone(),
        wnd_rx,
        &[
            CGSEventType::Known(KnownCGSEvent::WorkspaceDidChange),
            CGSEventType::Known(KnownCGSEvent::ManagedSpaceMembershipUpdated),
            CGSEventType::Known(KnownCGSEvent::SpaceWindowManagementCapabilitiesChanged),
            CGSEventType::Known(KnownCGSEvent::SpaceWindowDestroyed),
            CGSEventType::Known(KnownCGSEvent::SpaceWindowCreated),
            CGSEventType::Known(KnownCGSEvent::WindowClosed),
            CGSEventType::Known(KnownCGSEvent::WindowReordered),
            CGSEventType::Known(KnownCGSEvent::WindowUnhidden),
            CGSEventType::Known(KnownCGSEvent::WindowHidden),
            CGSEventType::Known(KnownCGSEvent::WindowManagerSpaceFrontConnectionChanged),
            CGSEventType::Known(KnownCGSEvent::WindowManagerGlobalFrontConnectionChanged),
            CGSEventType::Known(KnownCGSEvent::SpaceCreated),
            CGSEventType::Known(KnownCGSEvent::SpaceDestroyed),
        ],
        Some(window_tx_store.clone()),
    );

    let notification_center =
        NotificationCenter::new(wm_controller_sender.clone(), spaces_tx.clone(), input_tx.clone());
    let process_actor = ProcessActor::new(wm_controller_sender.clone(), spaces_tx);

    let menu = opts.menu_bar.then(|| {
        Menu::new(actor_config, menu_rx, events_tx.clone(), config_tx.clone(), mtm, config_path.clone())
    });
    let stack_line = opts.stack_line.then(|| {
        StackLine::new(
            config.settings.ui.stack_line.clone(),
            stack_line_rx,
            stack_line_tx.clone(),
            mtm,
            events_tx.clone(),
            CoordinateConverter::default(),
        )
    });
    let mission_control = mc_channel.map(|(tx, rx)| {
        MissionControlActor::new(
            config.settings.ui.mission_control.clone(),
            config.virtual_workspaces.mode == crate::common::config::WorkspaceMode::Global,
            rx,
            tx,
            reactor.clone(),
            mtm,
            input_tx.clone(),
            stack_line_tx.clone(),
        )
    });
    let mission_control_native = NativeMissionControl::new(events_tx.clone(), mc_native_rx);

    unsafe { AXUIElement::new_system_wide().set_messaging_timeout(1.0) };
    CGSetLocalEventsSuppressionInterval(0.0);
    CGEnableEventStateCombining(false);

    let input_config = config.clone();
    let input_wm_sender = wm_controller_sender.clone();
    spawn_supervised("input", move || {
        Input::new(input_config, events_tx, input_rx, input_wm_sender, mc_tx, native_motion_active)
            .run()
    });

    Executor::spawn_main(mtm, async move {
        join!(
            async move {
                if startup_ready.await.is_ok() {
                    crate::common::util::execute_startup_commands(&startup_commands);
                }
            },
            supervise("wm_controller", wm_controller.run()),
            supervise("notification_center", notification_center.watch_for_notifications()),
            supervise("spaces", spaces_actor.run()),
            async move {
                if let Some(menu) = menu {
                    supervise("menu", menu.run()).await;
                }
            },
            async move {
                if let Some(stack_line) = stack_line {
                    supervise("stack_line", stack_line.run()).await;
                }
            },
            supervise("window_notify", wn_actor.run()),
            supervise("mc_native", mission_control_native.run()),
            async move {
                if let Some(actor) = mission_control {
                    actor.run().await;
                }
            },
            supervise("process_actor", process_actor.run()),
        );
    });
    // bin/rift.rs keeps these alive by never returning from main; actors exit
    // when their channel's last sender goes.
    std::mem::forget((
        mc_native_tx,
        menu_tx,
        stack_line_tx,
        input_tx,
        wnd_tx,
        broadcast_tx,
        config_tx,
        reactor,
        wm_controller_sender,
    ));
    Ok(())
}
