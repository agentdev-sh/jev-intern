use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use calloop::channel::{self, Channel};
use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction};
use calloop_wayland_source::WaylandSource;
use memmap2::MmapMut;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb;

use crate::executor::command_exists;
use crate::ipc::{self, IpcCommand};
use crate::model::{InternAction, InternModel, ModelEvent};
use crate::ui::render::{
    panel_height, rgba_to_wl_argb8888, HitRegion, HitTarget, Renderer, MAX_ROWS, PANEL_WIDTH,
    ROW_HEIGHT,
};

const BTN_LEFT: u32 = 0x110;
const SHRINK_DELAY: Duration = Duration::from_millis(120);

pub enum AppMessage {
    Model(ModelEvent),
    Ipc(IpcCommand),
}

pub fn run_wayland_app(
    model: InternModel,
    initial_show: bool,
    initial_settings: bool,
    rx: Channel<AppMessage>,
    ipc_listener: Option<UnixListener>,
) -> Result<(), String> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("Failed to connect to Wayland display: {e}"))?;
    let (globals, event_queue) = registry_queue_init::<WaylandState>(&conn)
        .map_err(|e| format!("Failed to initialize Wayland registry: {e}"))?;
    let qh = event_queue.handle();

    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 4..=6, ())
        .or_else(|_| globals.bind(&qh, 1..=4, ()))
        .map_err(|e| format!("Wayland compositor unavailable: {e}"))?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| format!("Wayland wl_shm unavailable: {e}"))?;
    let layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1> =
        globals.bind(&qh, 1..=4, ()).ok();
    let xdg_wm_base: Option<xdg_wm_base::XdgWmBase> = globals.bind(&qh, 1..=6, ()).ok();
    if layer_shell.is_none() && xdg_wm_base.is_none() {
        return Err("Compositor supports neither wlr-layer-shell nor xdg-shell".to_string());
    }
    let fractional_scale_mgr: Option<
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    > = globals.bind(&qh, 1..=1, ()).ok();
    let viewporter: Option<wp_viewporter::WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let seat: Option<wl_seat::WlSeat> = globals
        .bind(&qh, 5..=9, ())
        .or_else(|_| globals.bind(&qh, 1..=5, ()))
        .ok();
    let _output: Option<wl_output::WlOutput> = globals.bind(&qh, 1..=4, ()).ok();

    let mut event_loop: EventLoop<WaylandState> =
        EventLoop::try_new().map_err(|e| format!("Failed to create calloop event loop: {e}"))?;
    let loop_handle = event_loop.handle();

    let mut state = WaylandState::new(
        qh,
        loop_handle.clone(),
        compositor,
        shm,
        layer_shell,
        xdg_wm_base,
        fractional_scale_mgr,
        viewporter,
        seat,
        model,
    );

    // Wayland source
    WaylandSource::new(conn, event_queue)
        .insert(loop_handle.clone())
        .map_err(|e| format!("Failed to register Wayland source: {e}"))?;

    // Background model + tray channel
    loop_handle
        .insert_source(rx, |event, _, state| {
            if let channel::Event::Msg(msg) = event {
                match msg {
                    AppMessage::Model(ev) => {
                        state.model.handle_event(ev);
                        state.after_model_change();
                    }
                    AppMessage::Ipc(cmd) => state.handle_ipc(cmd),
                }
            }
        })
        .map_err(|e| format!("Failed to insert message channel: {e}"))?;

    // Unix IPC listener for instant `intern toggle` / `intern show` / etc.
    if let Some(listener) = ipc_listener {
        loop_handle
            .insert_source(
                Generic::new(listener, Interest::READ, Mode::Level),
                |_, listener, state| {
                    while let Some(cmd) = ipc::accept_command(listener) {
                        state.handle_ipc(cmd);
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| format!("Failed to register IPC socket source: {e}"))?;
    }

    // Adaptive UI timer: fast (~16ms) while visible for native-rate key repeat and smooth shrink
    // timing; low-frequency (500ms) while hidden for near-zero idle wakeups.
    loop_handle
        .insert_source(Timer::from_duration(Duration::from_millis(50)), |_, _, state| {
            state.on_tick();
            TimeoutAction::ToDuration(state.next_timer_interval())
        })
        .map_err(|e| format!("Failed to register UI timer: {e}"))?;

    if initial_settings {
        state.show();
        state.model.open_settings();
        state.after_model_change();
    } else if initial_show {
        state.show();
    }

    while state.running {
        event_loop
            .dispatch(Some(Duration::from_millis(250)), &mut state)
            .map_err(|e| format!("Event loop error: {e}"))?;
        if state.model.should_quit {
            state.running = false;
        }
        if state.model.should_hide {
            state.hide();
        }
        if state.needs_redraw && state.visible && state.configured {
            state.redraw();
        }
    }

    state.destroy_surface();
    Ok(())
}

enum ShellSurface {
    Layer(zwlr_layer_surface_v1::ZwlrLayerSurfaceV1),
    Xdg {
        xdg_surface: xdg_surface::XdgSurface,
        toplevel: xdg_toplevel::XdgToplevel,
    },
}

struct RepeatKey {
    keycode: u32,
    next_fire: Instant,
    interval: Duration,
}

struct WaylandState {
    qh: QueueHandle<Self>,
    _loop_handle: LoopHandle<'static, Self>,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    xdg_wm_base: Option<xdg_wm_base::XdgWmBase>,
    fractional_scale_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    _seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,

    // Active window objects (only allocated while visible)
    surface: Option<wl_surface::WlSurface>,
    shell_surface: Option<ShellSurface>,
    fractional_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    viewport: Option<wp_viewport::WpViewport>,
    active_buffer: Option<(wl_buffer::WlBuffer, wl_shm_pool::WlShmPool, MmapMut, OwnedFd)>,

    // Display & sizing state
    visible: bool,
    configured: bool,
    running: bool,
    needs_redraw: bool,
    logical_width: f32,
    logical_height: f32,
    pending_shrink: Option<(f32, Instant)>,
    scale: f32,
    output_scale: i32,

    // Input & interaction state
    xkb_context: xkb::Context,
    xkb_keymap: Option<xkb::Keymap>,
    xkb_state: Option<xkb::State>,
    ctrl: bool,
    shift: bool,
    alt: bool,
    super_key: bool,
    repeat_rate: i32,
    repeat_delay: i32,
    repeat_key: Option<RepeatKey>,

    hover_pos: Option<(f32, f32)>,
    pointer_inside: bool,
    last_click: Option<(Instant, usize)>,
    scroll_offset: f32,
    hit_regions: Vec<HitRegion>,

    caret_visible: bool,
    last_caret_toggle: Instant,

    model: InternModel,
    renderer: Renderer,
}

impl WaylandState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        qh: QueueHandle<Self>,
        loop_handle: LoopHandle<'static, Self>,
        compositor: wl_compositor::WlCompositor,
        shm: wl_shm::WlShm,
        layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
        xdg_wm_base: Option<xdg_wm_base::XdgWmBase>,
        fractional_scale_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
        viewporter: Option<wp_viewporter::WpViewporter>,
        seat: Option<wl_seat::WlSeat>,
        model: InternModel,
    ) -> Self {
        let initial_h = panel_height(&model);
        Self {
            qh,
            _loop_handle: loop_handle,
            compositor,
            shm,
            layer_shell,
            xdg_wm_base,
            fractional_scale_mgr,
            viewporter,
            _seat: seat,
            keyboard: None,
            pointer: None,
            surface: None,
            shell_surface: None,
            fractional_scale: None,
            viewport: None,
            active_buffer: None,
            visible: false,
            configured: false,
            running: true,
            needs_redraw: false,
            logical_width: PANEL_WIDTH,
            logical_height: initial_h,
            pending_shrink: None,
            scale: 1.0,
            output_scale: 1,
            xkb_context: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            xkb_keymap: None,
            xkb_state: None,
            ctrl: false,
            shift: false,
            alt: false,
            super_key: false,
            repeat_rate: 25,
            repeat_delay: 400,
            repeat_key: None,
            hover_pos: None,
            pointer_inside: false,
            last_click: None,
            scroll_offset: 0.0,
            hit_regions: Vec::new(),
            caret_visible: true,
            last_caret_toggle: Instant::now(),
            model,
            renderer: Renderer::new(),
        }
    }

    fn handle_ipc(&mut self, cmd: IpcCommand) {
        match cmd {
            IpcCommand::Toggle => {
                if self.visible {
                    self.hide();
                } else {
                    self.show();
                }
            }
            IpcCommand::Show => {
                if !self.visible {
                    self.show();
                }
            }
            IpcCommand::Hide => self.hide(),
            IpcCommand::Settings => {
                if !self.visible {
                    self.show();
                }
                self.model.open_settings();
                self.after_model_change();
            }
            IpcCommand::Quit => {
                self.running = false;
            }
        }
    }

    fn show(&mut self) {
        if self.visible {
            return;
        }
        self.model.panel_will_show();
        self.logical_width = PANEL_WIDTH;
        self.logical_height = panel_height(&self.model);
        self.pending_shrink = None;
        self.scroll_offset = 0.0;
        self.caret_visible = true;
        self.last_caret_toggle = Instant::now();
        self.create_surface();
        self.visible = true;
        self.needs_redraw = true;
    }

    fn hide(&mut self) {
        if !self.visible {
            return;
        }
        self.visible = false;
        self.configured = false;
        self.repeat_key = None;
        self.pending_shrink = None;
        self.hover_pos = None;
        self.destroy_surface();
        self.model.reset();
    }

    fn create_surface(&mut self) {
        self.destroy_surface();
        let surface = self.compositor.create_surface(&self.qh, ());
        if let Some(ref mgr) = self.fractional_scale_mgr {
            self.fractional_scale = Some(mgr.get_fractional_scale(&surface, &self.qh, ()));
        }
        if let Some(ref vp) = self.viewporter {
            self.viewport = Some(vp.get_viewport(&surface, &self.qh, ()));
        }

        if let Some(ref layer_shell) = self.layer_shell {
            let layer_surface = layer_shell.get_layer_surface(
                &surface,
                None,
                zwlr_layer_shell_v1::Layer::Overlay,
                "intern".to_string(),
                &self.qh,
                (),
            );
            layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::Top);
            layer_surface.set_margin(140, 0, 0, 0);
            layer_surface.set_size(self.logical_width as u32, self.logical_height as u32);
            layer_surface
                .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
            layer_surface.set_exclusive_zone(-1);
            surface.commit();
            self.shell_surface = Some(ShellSurface::Layer(layer_surface));
        } else if let Some(ref xdg) = self.xdg_wm_base {
            let xdg_surface = xdg.get_xdg_surface(&surface, &self.qh, ());
            let toplevel = xdg_surface.get_toplevel(&self.qh, ());
            toplevel.set_title("Intern".to_string());
            toplevel.set_app_id("intern".to_string());
            toplevel.set_min_size(self.logical_width as i32, self.logical_height as i32);
            toplevel.set_max_size(self.logical_width as i32, self.logical_height as i32);
            surface.commit();
            self.shell_surface = Some(ShellSurface::Xdg {
                xdg_surface,
                toplevel,
            });
        }
        self.surface = Some(surface);
    }

    fn destroy_surface(&mut self) {
        if let Some((buf, pool, _, _)) = self.active_buffer.take() {
            buf.destroy();
            pool.destroy();
        }
        if let Some(shell) = self.shell_surface.take() {
            match shell {
                ShellSurface::Layer(ls) => ls.destroy(),
                ShellSurface::Xdg {
                    xdg_surface,
                    toplevel,
                } => {
                    toplevel.destroy();
                    xdg_surface.destroy();
                }
            }
        }
        if let Some(fs) = self.fractional_scale.take() {
            fs.destroy();
        }
        if let Some(vp) = self.viewport.take() {
            vp.destroy();
        }
        if let Some(s) = self.surface.take() {
            s.destroy();
        }
    }

    fn after_model_change(&mut self) {
        if self.model.should_quit {
            self.running = false;
            return;
        }
        if self.model.should_hide {
            self.hide();
            return;
        }
        self.ensure_selection_visible();
        self.request_height_update();
        self.reset_caret_blink();
        self.needs_redraw = true;
    }

    fn request_height_update(&mut self) {
        let target = panel_height(&self.model);
        if (target - self.logical_height).abs() < 0.5 {
            self.pending_shrink = None;
            return;
        }
        if target < self.logical_height && self.visible {
            self.pending_shrink = Some((target, Instant::now() + SHRINK_DELAY));
        } else {
            self.pending_shrink = None;
            self.apply_height(target);
        }
    }

    fn apply_height(&mut self, height: f32) {
        self.logical_height = height;
        if let Some(ref shell) = self.shell_surface {
            match shell {
                ShellSurface::Layer(ls) => {
                    ls.set_size(self.logical_width as u32, self.logical_height as u32);
                    if let Some(ref surface) = self.surface {
                        self.configured = false;
                        surface.commit();
                    }
                    return;
                }
                ShellSurface::Xdg { toplevel, .. } => {
                    toplevel.set_min_size(self.logical_width as i32, self.logical_height as i32);
                    toplevel.set_max_size(self.logical_width as i32, self.logical_height as i32);
                }
            }
        }
        self.needs_redraw = true;
    }

    fn next_timer_interval(&self) -> Duration {
        if !self.visible {
            Duration::from_millis(500)
        } else if self.repeat_key.is_some() || self.pending_shrink.is_some() {
            Duration::from_millis(15)
        } else {
            Duration::from_millis(50)
        }
    }

    fn on_tick(&mut self) {
        if !self.visible {
            return;
        }
        let now = Instant::now();
        if let Some((target_h, deadline)) = self.pending_shrink {
            if now >= deadline {
                self.pending_shrink = None;
                let fresh_target = panel_height(&self.model);
                if (fresh_target - target_h).abs() < 0.5 {
                    self.apply_height(target_h);
                }
            }
        }
        if let Some(mut rep) = self.repeat_key.take() {
            if now >= rep.next_fire {
                let code = rep.keycode;
                rep.next_fire = now + rep.interval;
                self.repeat_key = Some(rep);
                self.process_key(code, true);
            } else {
                self.repeat_key = Some(rep);
            }
        }
        if now.duration_since(self.last_caret_toggle) >= Duration::from_millis(530) {
            self.caret_visible = !self.caret_visible;
            self.last_caret_toggle = now;
            self.needs_redraw = true;
        }
    }

    fn reset_caret_blink(&mut self) {
        self.caret_visible = true;
        self.last_caret_toggle = Instant::now();
    }

    fn ensure_selection_visible(&mut self) {
        if self.model.hits.len() <= MAX_ROWS {
            self.scroll_offset = 0.0;
            return;
        }
        let view_h = (MAX_ROWS as f32) * ROW_HEIGHT;
        let sel_top = (self.model.selection as f32) * ROW_HEIGHT;
        let sel_bot = sel_top + ROW_HEIGHT;
        if sel_top < self.scroll_offset {
            self.scroll_offset = sel_top;
        } else if sel_bot > self.scroll_offset + view_h {
            self.scroll_offset = sel_bot - view_h;
        }
        let max_scroll = ((self.model.hits.len() as f32) * ROW_HEIGHT - view_h).max(0.0);
        self.scroll_offset = self.scroll_offset.clamp(0.0, max_scroll);
    }

    fn redraw(&mut self) {
        let Some(ref surface) = self.surface else {
            return;
        };
        let scale = if self.scale > 0.0 {
            self.scale
        } else {
            self.output_scale.max(1) as f32
        };
        let (pixmap, regions) = self.renderer.render(
            &self.model,
            self.logical_width,
            self.logical_height,
            scale,
            self.scroll_offset,
            self.hover_pos,
            self.caret_visible,
        );
        self.hit_regions = regions;

        let phys_w = pixmap.width() as i32;
        let phys_h = pixmap.height() as i32;
        let stride = phys_w * 4;
        let size = (stride * phys_h) as usize;

        let Ok(file) = create_shm_file(size) else {
            return;
        };
        let Ok(mut mmap) = (unsafe { MmapMut::map_mut(&file) }) else {
            return;
        };
        rgba_to_wl_argb8888(&pixmap, &mut mmap);

        let owned_fd: OwnedFd = file.into();
        let pool = self
            .shm
            .create_pool(owned_fd.as_fd(), size as i32, &self.qh, ());
        let buffer = pool.create_buffer(
            0,
            phys_w,
            phys_h,
            stride,
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );

        if let Some(ref vp) = self.viewport {
            vp.set_destination(self.logical_width as i32, self.logical_height as i32);
            surface.set_buffer_scale(1);
        } else {
            surface.set_buffer_scale(self.output_scale.max(1));
        }
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, phys_w, phys_h);
        surface.commit();

        if let Some((old_buf, old_pool, _, _)) = self
            .active_buffer
            .replace((buffer, pool, mmap, owned_fd))
        {
            old_buf.destroy();
            old_pool.destroy();
        }
        self.needs_redraw = false;
    }

    #[allow(non_upper_case_globals)]
    fn process_key(&mut self, keycode: u32, is_repeat: bool) {
        let Some(ref xkb_state) = self.xkb_state else {
            return;
        };
        let xkb_code = xkb::Keycode::new(keycode + 8);
        let keysym = xkb_state.key_get_one_sym(xkb_code);
        let utf8 = xkb_state.key_get_utf8(xkb_code);
        let raw_sym = keysym.raw();

        use xkb::keysyms::*;

        // Global launcher shortcuts: Ctrl+Q (quit) and Ctrl+, (Settings)
        if self.ctrl && !self.alt && !self.shift {
            if matches!(raw_sym, KEY_q | KEY_Q) {
                if !is_repeat {
                    self.model.should_quit = true;
                }
                return;
            }
            if raw_sym == KEY_comma {
                if !is_repeat {
                    if self.model.settings_visible {
                        self.model.settings_visible = false;
                    } else {
                        self.model.open_settings();
                    }
                    self.after_model_change();
                }
                return;
            }
        }

        // Preview overlay keys
        if self.model.preview_path.is_some() {
            if raw_sym == KEY_Escape || (self.ctrl && matches!(raw_sym, KEY_w | KEY_W)) {
                if !is_repeat {
                    self.model.preview_path = None;
                    self.scroll_offset = 0.0;
                    self.after_model_change();
                }
            } else if raw_sym == KEY_Down {
                self.scroll_offset += 34.0;
                self.needs_redraw = true;
            } else if raw_sym == KEY_Up {
                self.scroll_offset = (self.scroll_offset - 34.0).max(0.0);
                self.needs_redraw = true;
            }
            return;
        }

        // Settings overlay keys
        if self.model.settings_visible {
            if raw_sym == KEY_Escape {
                if !is_repeat {
                    self.model.settings_visible = false;
                    self.after_model_change();
                }
                return;
            }
            if raw_sym == KEY_Return || raw_sym == KEY_KP_Enter {
                if !is_repeat {
                    self.model.save_api_key();
                    self.after_model_change();
                }
                return;
            }
            if self.ctrl && matches!(raw_sym, KEY_s | KEY_S) {
                if !is_repeat {
                    self.model.save_api_key();
                    self.after_model_change();
                }
                return;
            }
            if self.ctrl && matches!(raw_sym, KEY_v | KEY_V) {
                if !is_repeat {
                    if let Some(pasted) = read_clipboard_text() {
                        self.model
                            .settings_api_key_draft
                            .push_str(pasted.trim());
                        self.after_model_change();
                    }
                }
                return;
            }
            if self.ctrl && matches!(raw_sym, KEY_u | KEY_U) {
                self.model.settings_api_key_draft.clear();
                self.after_model_change();
                return;
            }
            if raw_sym == KEY_BackSpace {
                self.model.settings_api_key_draft.pop();
                self.after_model_change();
                return;
            }
            if !self.ctrl && !self.alt && !self.super_key && is_printable(&utf8) {
                self.model.settings_api_key_draft.push_str(&utf8);
                self.after_model_change();
            }
            return;
        }

        // Escape cancels current overlay or hides panel
        if raw_sym == KEY_Escape && !self.ctrl && !self.alt && !self.shift {
            if !is_repeat {
                if !self.model.cancel_overlay() {
                    self.hide();
                } else {
                    self.after_model_change();
                }
            }
            return;
        }

        // Return / Enter
        if matches!(raw_sym, KEY_Return | KEY_KP_Enter) && !self.ctrl && !self.alt {
            if !is_repeat {
                if self.model.confirmation.is_some() {
                    self.model.execute_selection();
                } else if self.model.saving_workspace {
                    self.model.save_workspace();
                } else if self.model.actions_visible {
                    self.model.perform_selected_action();
                } else {
                    self.model.execute_selection();
                }
                self.after_model_change();
            }
            return;
        }

        // Workspace name editor input
        if self.model.saving_workspace {
            if raw_sym == KEY_BackSpace {
                self.model.workspace_name.pop();
                self.after_model_change();
            } else if self.ctrl && matches!(raw_sym, KEY_u | KEY_U) {
                self.model.workspace_name.clear();
                self.after_model_change();
            } else if self.ctrl && matches!(raw_sym, KEY_v | KEY_V) && !is_repeat {
                if let Some(pasted) = read_clipboard_text() {
                    self.model.workspace_name.push_str(pasted.trim());
                    self.after_model_change();
                }
            } else if !self.ctrl && !self.alt && !self.super_key && is_printable(&utf8) {
                self.model.workspace_name.push_str(&utf8);
                self.after_model_change();
            }
            return;
        }

        if self.model.confirmation.is_some() {
            return;
        }

        // Launcher action shortcuts (Ctrl / Ctrl+Shift)
        if self.ctrl && !self.alt {
            match (raw_sym, self.shift) {
                (KEY_k | KEY_K, false) => {
                    if !is_repeat {
                        self.model.toggle_actions();
                        self.after_model_change();
                    }
                    return;
                }
                (KEY_p | KEY_P, false) => {
                    if !is_repeat && self.model.available_actions().contains(&InternAction::Pin) {
                        self.model.perform_action(InternAction::Pin);
                        self.after_model_change();
                    }
                    return;
                }
                (KEY_y | KEY_Y, false) => {
                    if !is_repeat && self.model.available_actions().contains(&InternAction::Preview)
                    {
                        self.model.perform_action(InternAction::Preview);
                        self.after_model_change();
                    }
                    return;
                }
                (KEY_r | KEY_R, false) => {
                    if !is_repeat && self.model.available_actions().contains(&InternAction::Reveal) {
                        self.model.perform_action(InternAction::Reveal);
                        self.after_model_change();
                    }
                    return;
                }
                (KEY_c | KEY_C, true) => {
                    if !is_repeat && self.model.available_actions().contains(&InternAction::Copy) {
                        self.model.perform_action(InternAction::Copy);
                        self.after_model_change();
                    }
                    return;
                }
                (KEY_space, _) => {
                    if !is_repeat && self.model.available_actions().contains(&InternAction::Member) {
                        self.model.perform_action(InternAction::Member);
                        self.after_model_change();
                    }
                    return;
                }
                (KEY_u | KEY_U, false) => {
                    self.model.set_query(String::new());
                    self.after_model_change();
                    return;
                }
                (KEY_w | KEY_W, false) => {
                    let mut q = self.model.query.clone();
                    while q.ends_with(char::is_whitespace) {
                        q.pop();
                    }
                    while q.chars().last().is_some_and(|c| !c.is_whitespace()) {
                        q.pop();
                    }
                    self.model.set_query(q);
                    self.after_model_change();
                    return;
                }
                (KEY_v | KEY_V, false) => {
                    if !is_repeat {
                        if let Some(pasted) = read_clipboard_text() {
                            let mut q = self.model.query.clone();
                            q.push_str(&pasted.replace(['\r', '\n'], " "));
                            self.model.set_query(q);
                            self.after_model_change();
                        }
                    }
                    return;
                }
                _ => {}
            }
        }

        // Tab / Shift+Tab cycles scopes
        if matches!(raw_sym, KEY_Tab | KEY_ISO_Left_Tab)
            && !self.ctrl
            && !self.alt
            && !self.model.actions_visible
        {
            if !is_repeat {
                let backward = self.shift || raw_sym == KEY_ISO_Left_Tab;
                self.model.cycle_scope(backward);
                self.after_model_change();
            }
            return;
        }

        // Up / Down arrows
        if matches!(raw_sym, KEY_Down | KEY_Up) && !self.ctrl && !self.alt {
            let delta = if raw_sym == KEY_Down { 1 } else { -1 };
            if self.model.actions_visible {
                self.model.move_action_selection(delta);
            } else {
                self.model.move_selection(delta);
            }
            self.after_model_change();
            return;
        }

        // Backspace in search query
        if raw_sym == KEY_BackSpace && !self.model.actions_visible {
            let mut q = self.model.query.clone();
            if q.pop().is_some() {
                self.model.set_query(q);
                self.after_model_change();
            }
            return;
        }

        // Printable text typed into search field
        if !self.ctrl
            && !self.alt
            && !self.super_key
            && !self.model.actions_visible
            && is_printable(&utf8)
        {
            let mut q = self.model.query.clone();
            q.push_str(&utf8);
            self.model.set_query(q);
            self.after_model_change();
        }
    }

    fn handle_click(&mut self, x: f32, y: f32) {
        let target = self
            .hit_regions
            .iter()
            .rev()
            .find(|r| r.bounds.contains(x, y))
            .map(|r| r.target.clone());
        let Some(target) = target else {
            return;
        };
        match target {
            HitTarget::Scope(scope) => {
                self.model.set_scope(scope);
                self.after_model_change();
            }
            HitTarget::ToggleActions => {
                self.model.toggle_actions();
                self.after_model_change();
            }
            HitTarget::OpenSettingsLink => {
                self.model.open_settings();
                self.after_model_change();
            }
            HitTarget::Row(index) => {
                let now = Instant::now();
                let is_double = self
                    .last_click
                    .is_some_and(|(t, prev)| prev == index && now.duration_since(t) < Duration::from_millis(400));
                self.last_click = Some((now, index));
                self.model.select(index);
                if is_double {
                    self.model.execute_selection();
                }
                self.after_model_change();
            }
            HitTarget::MemberCheck(index) => {
                if let Some(cand) = self.model.hits.get(index).map(|h| h.candidate.clone()) {
                    self.model.toggle_member(&cand);
                    self.after_model_change();
                }
            }
            HitTarget::ExampleChip(text) => {
                self.model.set_scope(crate::scope::SearchScope::All);
                self.model.set_query(text);
                self.after_model_change();
            }
            HitTarget::ActionRow(action) => {
                self.model.perform_action(action);
                self.after_model_change();
            }
            HitTarget::ConfirmCancel => {
                self.model.cancel_overlay();
                self.after_model_change();
            }
            HitTarget::ConfirmEmptyTrash => {
                self.model.execute_selection();
                self.after_model_change();
            }
            HitTarget::WorkspaceCancel => {
                self.model.saving_workspace = false;
                self.after_model_change();
            }
            HitTarget::WorkspaceSave => {
                self.model.save_workspace();
                self.after_model_change();
            }
            HitTarget::SettingsSaveKey => {
                self.model.save_api_key();
                self.after_model_change();
            }
            HitTarget::SettingsToggleDeepSearch => {
                self.model.toggle_deep_search();
                self.after_model_change();
            }
            HitTarget::SettingsToggleBrowserHistory => {
                self.model.toggle_browser_history();
                self.after_model_change();
            }
            HitTarget::SettingsToggleLocalOnly => {
                self.model.toggle_local_only();
                self.after_model_change();
            }
            HitTarget::SettingsClearHistory => {
                self.model.clear_history();
                self.after_model_change();
            }
            HitTarget::SettingsClose => {
                self.model.settings_visible = false;
                self.after_model_change();
            }
            HitTarget::PreviewClose => {
                self.model.preview_path = None;
                self.scroll_offset = 0.0;
                self.after_model_change();
            }
            HitTarget::FooterStats => {}
        }
    }
}

fn create_shm_file(size: usize) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            c"intern-shm".as_ptr(),
            libc::MFD_CLOEXEC,
        )
    };
    let file = if fd >= 0 {
        unsafe { std::fs::File::from_raw_fd(fd as i32) }
    } else {
        tempfile::tempfile()?
    };
    file.set_len(size as u64)?;
    Ok(file)
}

fn is_printable(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| !c.is_control())
}

fn read_clipboard_text() -> Option<String> {
    if command_exists("wl-paste") {
        let out = Command::new("wl-paste")
            .args(["--no-newline"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if out.status.success() {
            return String::from_utf8(out.stdout).ok();
        }
    }
    None
}

// ---------- Wayland Dispatch Implementations ----------

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event {
            state.output_scale = factor.max(1);
            if state.fractional_scale.is_none() {
                state.scale = state.output_scale as f32;
                state.needs_redraw = true;
            }
        }
    }
}

impl Dispatch<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        _: wp_fractional_scale_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            let new_scale = (scale as f32 / 120.0).max(1.0);
            if (new_scale - state.scale).abs() > 0.001 {
                state.scale = new_scale;
                state.needs_redraw = true;
            }
        }
    }
}

impl Dispatch<wp_viewporter::WpViewporter, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wp_viewporter::WpViewporter,
        _: wp_viewporter::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_viewport::WpViewport, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wp_viewport::WpViewport,
        _: wp_viewport::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);
                if width > 0 {
                    state.logical_width = width as f32;
                }
                if height > 0 {
                    state.logical_height = height as f32;
                }
                state.configured = true;
                state.needs_redraw = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.hide();
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WaylandState {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for WaylandState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.configured = true;
            state.needs_redraw = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 {
                    state.logical_width = width as f32;
                }
                if height > 0 {
                    state.logical_height = height as f32;
                }
            }
            xdg_toplevel::Event::Close => {
                state.hide();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                let keymap = unsafe {
                    xkb::Keymap::new_from_fd(
                        &state.xkb_context,
                        fd,
                        size as usize,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    )
                };
                if let Ok(Some(km)) = keymap {
                    let xkb_state = xkb::State::new(&km);
                    state.xkb_keymap = Some(km);
                    state.xkb_state = Some(xkb_state);
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(ref mut xkb_state) = state.xkb_state {
                    xkb_state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                    state.ctrl = xkb_state.mod_name_is_active(
                        xkb::MOD_NAME_CTRL,
                        xkb::STATE_MODS_EFFECTIVE,
                    );
                    state.shift = xkb_state.mod_name_is_active(
                        xkb::MOD_NAME_SHIFT,
                        xkb::STATE_MODS_EFFECTIVE,
                    );
                    state.alt = xkb_state.mod_name_is_active(
                        xkb::MOD_NAME_ALT,
                        xkb::STATE_MODS_EFFECTIVE,
                    );
                    state.super_key = xkb_state.mod_name_is_active(
                        xkb::MOD_NAME_LOGO,
                        xkb::STATE_MODS_EFFECTIVE,
                    );
                }
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.repeat_rate = rate;
                state.repeat_delay = delay;
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(key_state),
                ..
            } => match key_state {
                wl_keyboard::KeyState::Pressed => {
                    state.process_key(key, false);
                    if state.repeat_rate > 0 {
                        let repeats = state
                            .xkb_keymap
                            .as_ref()
                            .is_some_and(|km| km.key_repeats(xkb::Keycode::new(key + 8)));
                        if repeats {
                            let interval = Duration::from_secs_f64(1.0 / (state.repeat_rate as f64));
                            state.repeat_key = Some(RepeatKey {
                                keycode: key,
                                next_fire: Instant::now()
                                    + Duration::from_millis(state.repeat_delay.max(50) as u64),
                                interval,
                            });
                        }
                    }
                }
                wl_keyboard::KeyState::Released => {
                    if state.repeat_key.as_ref().is_some_and(|r| r.keycode == key) {
                        state.repeat_key = None;
                    }
                }
                _ => {}
            },
            wl_keyboard::Event::Leave { .. } => {
                state.repeat_key = None;
                // Hide when focus leaves the launcher (unless executing or in Settings/Preview)
                if state.visible
                    && !state.model.is_executing
                    && !state.model.settings_visible
                    && state.model.preview_path.is_none()
                {
                    state.hide();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_inside = true;
                state.hover_pos = Some((surface_x as f32, surface_y as f32));
                state.needs_redraw = true;
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_inside = false;
                state.hover_pos = None;
                state.needs_redraw = true;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.hover_pos = Some((surface_x as f32, surface_y as f32));
                state.needs_redraw = true;
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } => {
                if button == BTN_LEFT {
                    if let Some((x, y)) = state.hover_pos {
                        state.handle_click(x, y);
                    }
                }
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } => {
                if state.model.preview_path.is_some() {
                    state.scroll_offset = (state.scroll_offset + (value as f32) * 2.0).max(0.0);
                    state.needs_redraw = true;
                } else if state.model.hits.len() > MAX_ROWS {
                    let max_scroll =
                        ((state.model.hits.len() - MAX_ROWS) as f32) * ROW_HEIGHT;
                    state.scroll_offset =
                        (state.scroll_offset + (value as f32) * 2.5).clamp(0.0, max_scroll);
                    state.needs_redraw = true;
                }
            }
            _ => {}
        }
    }
}

#[allow(dead_code)]
fn _keep_write_import() {
    let _ = std::io::sink().flush();
}
