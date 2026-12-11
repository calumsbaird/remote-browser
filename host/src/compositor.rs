//! The host's own Wayland compositor: a private, headless display for the browser.
//!
//! It runs on a thread of its own with one output and no screen. Every window is made
//! fullscreen on that output, and each time a window changes the output is drawn into
//! memory and kept as the latest frame, which the video encoder reads. The output is sized
//! to the viewer, so the browser's window is exactly the page the viewer sees.
//!
//! This build draws in software (pixman). Chrome draws its own pixels and hands them over
//! in shared memory, so the compositor mostly copies them.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::backend::renderer::{Bind, Offscreen};
use smithay::desktop::{space::render_output, PopupKind, PopupManager, Space, Window};
use smithay::input::{keyboard::XkbConfig, Seat, SeatHandler, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::channel::{self, Event as ChannelEvent};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{EventLoop, Interest, LoopSignal, Mode as PollMode, PostAction};
use smithay::reexports::pixman;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_seat, wl_surface::WlSurface};
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle, ListeningSocket};
use smithay::utils::{Serial, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    get_parent, is_sync_subsurface, send_surface_state, with_states, CompositorClientState, CompositorHandler, CompositorState,
};
use smithay::wayland::fractional_scale::{with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState};
use smithay::wayland::selection::data_device::{ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::{
    delegate_compositor, delegate_data_device, delegate_fractional_scale, delegate_output, delegate_seat, delegate_shm, delegate_viewporter,
    delegate_xdg_decoration, delegate_xdg_shell,
};
use tracing::{debug, info, warn};

/// One drawn picture of the output: `width`×`height` pixels, 4 bytes each in B, G, R, A order.
#[derive(Clone)]
pub struct Frame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<Vec<u8>>,
}

/// The latest frame, for whoever wants it.
#[derive(Default)]
pub struct Frames {
    latest: Mutex<Option<Frame>>,
    cv: Condvar,
    closed: AtomicBool,
}

impl Frames {
    fn publish(&self, f: Frame) {
        *self.latest.lock().unwrap() = Some(f);
        self.cv.notify_all();
    }

    /// Wait up to `timeout` for a frame newer than `seq`.
    pub fn newer_than(&self, seq: u64, timeout: Duration) -> Option<Frame> {
        let g = self.latest.lock().unwrap();
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout, |f| f.as_ref().map(|f| f.seq <= seq).unwrap_or(true) && !self.closed.load(Ordering::Relaxed))
            .unwrap();
        g.as_ref().filter(|f| f.seq > seq).cloned()
    }

    /// Wake anyone waiting, e.g. so they can see that they should stop.
    pub fn wake(&self) {
        let _g = self.latest.lock().unwrap();
        self.cv.notify_all();
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

enum Cmd {
    Resize { width: u32, height: u32, scale: f64, done: tokio::sync::oneshot::Sender<()> },
}

/// A running compositor. Dropping it stops it.
pub struct Compositor {
    pub runtime_dir: PathBuf,
    pub wayland_display: String,
    /// The GPU it renders on, if any.
    pub gpu: Option<PathBuf>,
    pub frames: Arc<Frames>,
    cmds: channel::Sender<Cmd>,
    stop: LoopSignal,
    thread: Option<JoinHandle<()>>,
}

impl Compositor {
    /// Start a compositor whose output is `width`×`height` pixels.
    pub fn start(width: u32, height: u32) -> Result<Compositor> {
        let runtime_dir = crate::display::private_dir("rb-wayland")?;
        let r = Self::start_in(runtime_dir.clone(), width, height);
        if r.is_err() {
            let _ = std::fs::remove_dir_all(&runtime_dir);
        }
        r
    }

    fn start_in(runtime_dir: PathBuf, width: u32, height: u32) -> Result<Compositor> {
        let wayland_display = "wayland-0".to_string();
        let socket = ListeningSocket::bind_absolute(runtime_dir.join(&wayland_display)).context("making the Wayland socket")?;
        let frames = Arc::new(Frames::default());
        let (cmds, cmd_rx) = channel::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let f = frames.clone();
        let thread = std::thread::Builder::new().name("compositor".into()).spawn(move || {
            if let Err(e) = run(socket, cmd_rx, f.clone(), width, height, ready_tx.clone()) {
                warn!("compositor stopped: {e:#}");
                let _ = ready_tx.send(Err(e));
            }
            f.closed.store(true, Ordering::Relaxed);
            f.wake();
        })?;
        let stop = match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(e),
            Err(_) => bail!("the compositor did not start"),
        };
        info!(dir = %runtime_dir.display(), "started a private Wayland display (software rendering)");
        Ok(Compositor { runtime_dir, wayland_display, gpu: None, frames, cmds, stop, thread: Some(thread) })
    }

    /// Size the output to the viewer: `width`×`height` CSS pixels at `scale` device pixels each.
    /// The browser fills the output, so this sizes the page and sets its devicePixelRatio.
    pub async fn set_size(&self, width: u32, height: u32, scale: f32) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmds
            .send(Cmd::Resize { width, height, scale: scale as f64, done: tx })
            .map_err(|_| anyhow!("the compositor has stopped"))?;
        rx.await.map_err(|_| anyhow!("the compositor has stopped"))
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.stop.stop();
        self.stop.wakeup();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

#[derive(Default)]
struct ClientState {
    compositor: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// How often the output is drawn, at most.
const TICK: Duration = Duration::from_millis(16);

struct State {
    dh: DisplayHandle,
    compositor: CompositorState,
    xdg_shell: XdgShellState,
    shm: ShmState,
    seat_state: SeatState<State>,
    seat: Seat<State>,
    data_device: DataDeviceState,
    _outputs: OutputManagerState,
    _viewporter: ViewporterState,
    _decoration: XdgDecorationState,
    _fractional: FractionalScaleManagerState,
    space: Space<Window>,
    popups: PopupManager,
    output: Output,
    scale: f64,
    /// Something changed since the output was last drawn.
    dirty: bool,
    /// Resizes that finish once a picture at the new size is drawn.
    resized: Vec<tokio::sync::oneshot::Sender<()>>,
    started: Instant,
}

impl State {
    /// The output's size in the units windows are sized in.
    fn logical_size(&self) -> Size<i32, smithay::utils::Logical> {
        let mode = self.output.current_mode().unwrap();
        mode.size.to_f64().to_logical(self.scale).to_i32_round()
    }

    fn window_for(&self, surface: &WlSurface) -> Option<Window> {
        self.space.elements().find(|w| w.toplevel().map(|t| t.wl_surface() == surface).unwrap_or(false)).cloned()
    }

    /// Tell a window's surfaces the scale to draw at.
    fn send_scale(&self, w: &Window) {
        let scale = self.scale;
        w.with_surfaces(|surface, states| {
            with_fractional_scale(states, |fs| fs.set_preferred_scale(scale));
            send_surface_state(surface, states, scale.ceil() as i32, Transform::Normal);
        });
    }

    fn resize(&mut self, width: u32, height: u32, scale: f64) {
        let (pw, ph) = ((width as f64 * scale).round() as i32, (height as f64 * scale).round() as i32);
        let mode = OutputMode { size: (pw, ph).into(), refresh: 60_000 };
        self.scale = scale;
        self.output.change_current_state(Some(mode), Some(Transform::Normal), Some(Scale::Fractional(scale)), Some((0, 0).into()));
        self.output.set_preferred(mode);
        let size = self.logical_size();
        for w in self.space.elements().cloned().collect::<Vec<_>>() {
            self.send_scale(&w);
            if let Some(t) = w.toplevel() {
                t.with_pending_state(|s| s.size = Some(size));
                t.send_pending_configure();
            }
        }
        self.dirty = true;
        debug!(pw, ph, scale, "output resized");
    }

    /// Give the keyboard to the newest shown window, so the browser knows it is the active one.
    fn focus_top(&mut self) {
        let top = self
            .space
            .elements()
            .rev()
            .filter_map(|w| w.toplevel())
            .find(|t| t.is_initial_configure_sent())
            .map(|t| t.wl_surface().clone());
        if let Some(kb) = self.seat.get_keyboard() {
            if kb.current_focus() != top {
                kb.set_focus(self, top, SERIAL_COUNTER.next_serial());
            }
        }
    }
}

fn run(
    socket: ListeningSocket,
    cmd_rx: channel::Channel<Cmd>,
    frames: Arc<Frames>,
    width: u32,
    height: u32,
    ready: std::sync::mpsc::Sender<Result<LoopSignal>>,
) -> Result<()> {
    let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
    let display: Display<State> = Display::new()?;
    let dh = display.handle();

    let output = Output::new(
        "HEADLESS-1".into(),
        PhysicalProperties { size: (0, 0).into(), subpixel: Subpixel::Unknown, make: "remote-browser".into(), model: "virtual".into() },
    );
    let _global = output.create_global::<State>(&dh);
    let mut seat_state = SeatState::new();
    let mut seat = seat_state.new_wl_seat(&dh, "seat0");
    seat.add_keyboard(XkbConfig::default(), 600, 25).map_err(|e| anyhow!("keyboard: {e:?}"))?;
    seat.add_pointer();

    let mut state = State {
        compositor: CompositorState::new::<State>(&dh),
        xdg_shell: XdgShellState::new::<State>(&dh),
        shm: ShmState::new::<State>(&dh, vec![]),
        seat_state,
        seat,
        data_device: DataDeviceState::new::<State>(&dh),
        _outputs: OutputManagerState::new_with_xdg_output::<State>(&dh),
        _viewporter: ViewporterState::new::<State>(&dh),
        _decoration: XdgDecorationState::new::<State>(&dh),
        _fractional: FractionalScaleManagerState::new::<State>(&dh),
        space: Space::default(),
        popups: PopupManager::default(),
        output: output.clone(),
        scale: 1.0,
        dirty: true,
        resized: vec![],
        started: Instant::now(),
        dh: dh.clone(),
    };
    state.resize(width, height, 1.0);
    state.space.map_output(&output, (0, 0));

    let h = event_loop.handle();
    h.insert_source(Generic::new(socket, Interest::READ, PollMode::Level), |_, socket, state| {
        while let Some(stream) = socket.accept()? {
            if let Err(e) = state.dh.insert_client(stream, Arc::new(ClientState::default())) {
                warn!("Wayland client: {e}");
            }
        }
        Ok(PostAction::Continue)
    })
    .map_err(|e| anyhow!("{e}"))?;
    h.insert_source(Generic::new(display, Interest::READ, PollMode::Level), |_, display, state| {
        // SAFETY: the display is not dropped while the loop runs.
        unsafe { display.get_mut().dispatch_clients(state)? };
        Ok(PostAction::Continue)
    })
    .map_err(|e| anyhow!("{e}"))?;
    h.insert_source(cmd_rx, |ev, _, state| match ev {
        ChannelEvent::Msg(Cmd::Resize { width, height, scale, done }) => {
            state.resize(width, height, scale);
            state.resized.push(done);
        }
        ChannelEvent::Closed => {}
    })
    .map_err(|e| anyhow!("{e}"))?;

    // The drawing target is kept between frames, so only what changed is drawn again.
    let mut renderer = PixmanRenderer::new().map_err(|e| anyhow!("pixman: {e}"))?;
    let mut damage = OutputDamageTracker::from_output(&output);
    let mut target: Option<(Size<i32, smithay::utils::Buffer>, pixman::Image<'static, 'static>)> = None;
    let mut seq = 0u64;
    h.insert_source(Timer::from_duration(TICK), move |_, _, state| {
        if state.dirty {
            state.dirty = false;
            match draw(state, &mut renderer, &mut damage, &mut target) {
                Ok(Some((w, h, bgra))) => {
                    seq += 1;
                    frames.publish(Frame { seq, width: w, height: h, bgra: Arc::new(bgra) });
                }
                Ok(None) => {}
                Err(e) => warn!("drawing the output: {e:#}"),
            }
            for done in state.resized.drain(..) {
                let _ = done.send(());
            }
        }
        let (output, now) = (state.output.clone(), state.started.elapsed());
        for w in state.space.elements() {
            w.send_frame(&output, now, Some(Duration::ZERO), |_, _| Some(output.clone()));
        }
        TimeoutAction::ToDuration(TICK)
    })
    .map_err(|e| anyhow!("{e}"))?;

    let _ = ready.send(Ok(event_loop.get_signal()));
    event_loop.run(None, &mut state, |state| {
        state.space.refresh();
        state.popups.cleanup();
        let _ = state.dh.flush_clients();
    })?;
    Ok(())
}

/// Draw the output into memory. Returns the picture if anything on it changed.
fn draw(
    state: &mut State,
    renderer: &mut PixmanRenderer,
    damage: &mut OutputDamageTracker,
    target: &mut Option<(Size<i32, smithay::utils::Buffer>, pixman::Image<'static, 'static>)>,
) -> Result<Option<(u32, u32, Vec<u8>)>> {
    let size = state.output.current_mode().unwrap().size;
    let bsize: Size<i32, smithay::utils::Buffer> = (size.w, size.h).into();
    let mut age = 1;
    if target.as_ref().map(|(s, _)| *s != bsize).unwrap_or(true) {
        let img = renderer.create_buffer(Fourcc::Argb8888, bsize).map_err(|e| anyhow!("{e}"))?;
        *target = Some((bsize, img));
        age = 0;
    }
    let (_, img) = target.as_mut().unwrap();
    {
        let mut fb = renderer.bind(img).map_err(|e| anyhow!("{e}"))?;
        let r = render_output::<_, WaylandSurfaceRenderElement<PixmanRenderer>, _, _>(
            &state.output,
            renderer,
            &mut fb,
            1.0,
            age,
            [&state.space],
            &[],
            damage,
            [1.0, 1.0, 1.0, 1.0],
        )
        .map_err(|e| anyhow!("{e:?}"))?;
        if r.damage.is_none() && age != 0 {
            return Ok(None);
        }
    }
    let (w, h, stride) = (img.width(), img.height(), img.stride());
    // SAFETY: the image is `stride`×`h` bytes and nothing else uses it while we read.
    let data = unsafe { std::slice::from_raw_parts(img.data() as *const u8, stride * h) };
    let mut out = Vec::with_capacity(w * h * 4);
    for row in data.chunks_exact(stride) {
        out.extend_from_slice(&row[..w * 4]);
    }
    Ok(Some((w as u32, h as u32, out)))
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(p) = get_parent(&root) {
                root = p;
            }
            if let Some(w) = self.window_for(&root) {
                w.on_commit();
                if root == *surface {
                    let t = w.toplevel().unwrap();
                    if !t.is_initial_configure_sent() {
                        self.send_scale(&w);
                        t.send_configure();
                    } else {
                        // Focus a window once it is shown; some clients cannot take it sooner.
                        self.focus_top();
                    }
                }
            }
        }
        self.popups.commit(surface);
        if let Some(PopupKind::Xdg(p)) = self.popups.find_popup(surface) {
            if !p.is_initial_configure_sent() {
                let _ = p.send_configure();
            }
        }
        self.dirty = true;
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let size = self.logical_size();
        surface.with_pending_state(|s| {
            s.states.set(xdg_toplevel::State::Fullscreen);
            s.states.set(xdg_toplevel::State::Activated);
            s.size = Some(size);
        });
        self.space.map_element(Window::new_wayland_window(surface), (0, 0), true);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(w) = self.window_for(surface.wl_surface()) {
            self.space.unmap_elem(&w);
        }
        self.focus_top();
        self.dirty = true;
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        surface.with_pending_state(|s| s.geometry = positioner.get_geometry());
        if let Err(e) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            warn!("popup: {e}");
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|s| {
            s.geometry = positioner.get_geometry();
            s.positioner = positioner;
        });
        surface.send_repositioned(token);
        let _ = surface.send_configure();
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    // Every window stays fullscreen on the one output.
    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>) {
        surface.send_configure();
    }
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        surface.send_configure();
    }
    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.send_configure();
    }
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}

impl OutputHandler for State {}

// A clipboard, so copy and paste work inside the browser.
impl SelectionHandler for State {
    type SelectionUserData = ();
}
impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}
impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {}

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.request_mode(toplevel, DecorationMode::ServerSide);
    }
}

impl FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self.scale;
        with_states(&surface, |states| with_fractional_scale(states, |fs| fs.set_preferred_scale(scale)));
    }
}

delegate_compositor!(State);
delegate_shm!(State);
delegate_xdg_shell!(State);
delegate_seat!(State);
delegate_data_device!(State);
delegate_output!(State);
delegate_viewporter!(State);
delegate_xdg_decoration!(State);
delegate_fractional_scale!(State);
