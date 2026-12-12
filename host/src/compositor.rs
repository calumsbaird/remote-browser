//! The host's own Wayland compositor: a private, headless display for the browser.
//!
//! It runs on a thread of its own with one output and no screen. Every window is made
//! fullscreen on that output, and each time a window changes the output is drawn into
//! memory and kept as the latest frame, which the video encoder reads. The output is sized
//! to the viewer, so the browser's window is exactly the page the viewer sees.
//!
//! It draws with OpenGL ES on a GPU render node (/dev/dri/renderD*) where there is one, and
//! offers linux-dmabuf, so Chrome draws on the GPU too and hands its pictures over as GPU
//! buffers. With no usable GPU it draws in software (pixman), and Chrome hands its pixels
//! over in shared memory. `RB_GPU` picks the render node, or `none` for software.
use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::gbm::GbmDevice;
use smithay::backend::allocator::Fourcc;
use smithay::backend::drm::DrmDeviceFd;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::gles::{GlesRenderbuffer, GlesRenderer};
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::backend::renderer::{Bind, ExportMem, ImportDma, Offscreen};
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
use smithay::utils::{DeviceFd, Rectangle, Serial, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier};
use smithay::wayland::compositor::{
    get_parent, is_sync_subsurface, send_surface_state, with_states, CompositorClientState, CompositorHandler, CompositorState,
};
use smithay::wayland::fractional_scale::{with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData};
use smithay::wayland::selection::data_device::{ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::{
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_fractional_scale, delegate_output, delegate_seat, delegate_shm, delegate_viewporter,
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
        let (stop, gpu) = match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(e),
            Err(_) => bail!("the compositor did not start"),
        };
        match &gpu {
            Some(g) => info!(dir = %runtime_dir.display(), gpu = %g.display(), "started a private Wayland display on the GPU"),
            None => info!(dir = %runtime_dir.display(), "started a private Wayland display (software rendering)"),
        }
        Ok(Compositor { runtime_dir, wayland_display, gpu, frames, cmds, stop, thread: Some(thread) })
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
    dmabuf: DmabufState,
    renderer: Renderer,
    /// The browser has handed over a GPU buffer.
    dmabuf_seen: bool,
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

    /// Whether a new window is the browser's own UI rather than a browser window: it has no
    /// app id while another window is already shown. Chrome gives its windows an app id
    /// (google-chrome, chromium) and its bubbles none. The first window is always shown.
    fn is_browser_ui(&self, t: &ToplevelSurface) -> bool {
        let app_id = with_states(t.wl_surface(), |st| st.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().app_id.clone()));
        t.parent().is_none()
            && app_id.unwrap_or_default().is_empty()
            && self.space.elements().any(|w| w.toplevel().map(|o| o.wl_surface() != t.wl_surface() && o.is_initial_configure_sent()).unwrap_or(false))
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
    ready: std::sync::mpsc::Sender<Result<(LoopSignal, Option<PathBuf>)>>,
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

    let (renderer, gpu) = open_renderer();
    let mut dmabuf = DmabufState::new();
    let mut _dmabuf_global = None;
    if let (Renderer::Gles(r), Some((_, dev))) = (&renderer, &gpu) {
        // Feedback names the device, so the browser allocates its buffers on the same GPU.
        let formats = r.dmabuf_formats();
        let feedback = DmabufFeedbackBuilder::new(*dev, formats).build().context("dmabuf feedback")?;
        _dmabuf_global = Some(dmabuf.create_global_with_default_feedback::<State>(&dh, &feedback));
    }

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
        dmabuf,
        renderer,
        dmabuf_seen: false,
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
    let mut damage = OutputDamageTracker::from_output(&output);
    let mut target = Target::None;
    let mut seq = 0u64;
    h.insert_source(Timer::from_duration(TICK), move |_, _, state| {
        if state.dirty {
            state.dirty = false;
            match draw(state, &mut damage, &mut target) {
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

    let _ = ready.send(Ok((event_loop.get_signal(), gpu.map(|(p, _)| p))));
    event_loop.run(None, &mut state, |state| {
        state.space.refresh();
        state.popups.cleanup();
        let _ = state.dh.flush_clients();
    })?;
    Ok(())
}

// One for the compositor's life, so its size does not matter.
#[allow(clippy::large_enum_variant)]
enum Renderer {
    Gles(GlesRenderer),
    Pixman(PixmanRenderer),
}

/// Open a GPU to draw on: `RB_GPU` if set, else the first render node that works. Without
/// one, draw in software. Returns the renderer, and the GPU's path and device number.
fn open_renderer() -> (Renderer, Option<(PathBuf, libc::dev_t)>) {
    let nodes = match std::env::var_os("RB_GPU") {
        Some(v) if v == "none" => vec![],
        Some(v) => vec![PathBuf::from(v)],
        None => crate::display::render_nodes(),
    };
    for node in nodes {
        match open_gles(&node) {
            Ok((r, dev)) => return (Renderer::Gles(r), Some((node, dev))),
            Err(e) => info!(gpu = %node.display(), "cannot draw on this GPU: {e:#}"),
        }
    }
    (Renderer::Pixman(PixmanRenderer::new().expect("pixman")), None)
}

fn open_gles(node: &Path) -> Result<(GlesRenderer, libc::dev_t)> {
    let file = File::options().read(true).write(true).open(node).with_context(|| format!("opening {}", node.display()))?;
    let fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
    let dev = fd.dev_id().context("device number")?;
    let gbm = GbmDevice::new(fd).context("GBM")?;
    // SAFETY: the GBM device lives as long as the EGL display, which keeps it.
    let display = unsafe { EGLDisplay::new(gbm) }.map_err(|e| anyhow!("EGL: {e}"))?;
    let context = EGLContext::new(&display).map_err(|e| anyhow!("EGL context: {e}"))?;
    // SAFETY: the context is new and used only by this renderer, on this thread.
    let renderer = unsafe { GlesRenderer::new(context) }.map_err(|e| anyhow!("GLES: {e}"))?;
    Ok((renderer, dev))
}

/// Where the output is drawn, kept between frames.
enum Target {
    None,
    Gles(Size<i32, smithay::utils::Buffer>, GlesRenderbuffer),
    Pixman(Size<i32, smithay::utils::Buffer>, pixman::Image<'static, 'static>),
}

/// Draw the output into memory. Returns the picture (BGRA) if anything on it changed.
fn draw(state: &mut State, damage: &mut OutputDamageTracker, target: &mut Target) -> Result<Option<(u32, u32, Vec<u8>)>> {
    let size = state.output.current_mode().unwrap().size;
    let bsize: Size<i32, smithay::utils::Buffer> = (size.w, size.h).into();
    let (output, space) = (&state.output, &state.space);
    let clear = [1.0, 1.0, 1.0, 1.0];
    match &mut state.renderer {
        Renderer::Gles(r) => {
            let mut age = 1;
            if !matches!(target, Target::Gles(s, _) if *s == bsize) {
                let rb: GlesRenderbuffer = r.create_buffer(Fourcc::Abgr8888, bsize).map_err(|e| anyhow!("{e}"))?;
                *target = Target::Gles(bsize, rb);
                age = 0;
            }
            let Target::Gles(_, rb) = target else { unreachable!() };
            let mut fb = r.bind(rb).map_err(|e| anyhow!("{e}"))?;
            let res = render_output::<_, WaylandSurfaceRenderElement<GlesRenderer>, _, _>(output, r, &mut fb, 1.0, age, [space], &[], damage, clear)
                .map_err(|e| anyhow!("{e:?}"))?;
            if res.damage.is_none() && age != 0 {
                return Ok(None);
            }
            let rect = Rectangle::from_size(bsize);
            // Read back as BGRA where the driver can (GL_EXT_read_format_bgra), else RGBA and swap.
            let (map, swap) = match r.copy_framebuffer(&fb, rect, Fourcc::Argb8888) {
                Ok(m) => (m, false),
                Err(_) => (r.copy_framebuffer(&fb, rect, Fourcc::Abgr8888).map_err(|e| anyhow!("reading back: {e}"))?, true),
            };
            drop(fb);
            // The mapping says flipped, as GL reads bottom row first, but smithay draws offscreen
            // targets upside down in GL's terms, so the rows come back top first.
            let data = r.map_texture(&map).map_err(|e| anyhow!("reading back: {e}"))?;
            let (w, h) = (size.w as usize, size.h as usize);
            let mut out = data[..w * h * 4].to_vec();
            if swap {
                for px in out.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
            }
            Ok(Some((w as u32, h as u32, out)))
        }
        Renderer::Pixman(r) => {
            let mut age = 1;
            if !matches!(target, Target::Pixman(s, _) if *s == bsize) {
                let img = r.create_buffer(Fourcc::Argb8888, bsize).map_err(|e| anyhow!("{e}"))?;
                *target = Target::Pixman(bsize, img);
                age = 0;
            }
            let Target::Pixman(_, img) = target else { unreachable!() };
            {
                let mut fb = r.bind(img).map_err(|e| anyhow!("{e}"))?;
                let res = render_output::<_, WaylandSurfaceRenderElement<PixmanRenderer>, _, _>(output, r, &mut fb, 1.0, age, [space], &[], damage, clear)
                    .map_err(|e| anyhow!("{e:?}"))?;
                if res.damage.is_none() && age != 0 {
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
    }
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
                        if self.is_browser_ui(t) {
                            // A bubble of the browser's own, such as "Can't update Chrome". The
                            // viewer's input goes to the page, so nothing could close it: leave
                            // it off the output, at its own size, and keep the keyboard on the page.
                            let title = with_states(surface, |st| {
                                st.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().title.clone())
                            });
                            info!(title = title.as_deref().unwrap_or(""), "the browser opened a window of its own; not shown in the viewer");
                            self.space.unmap_elem(&w);
                            t.with_pending_state(|s| {
                                s.states.unset(xdg_toplevel::State::Fullscreen);
                                s.states.unset(xdg_toplevel::State::Activated);
                                s.size = None;
                            });
                            t.send_configure();
                            self.dirty = true;
                            return;
                        }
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

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        let ok = match &mut self.renderer {
            Renderer::Gles(r) => r.import_dmabuf(&dmabuf, None).map_err(|e| debug!("dmabuf import: {e}")).is_ok(),
            Renderer::Pixman(_) => false,
        };
        if ok {
            if !self.dmabuf_seen {
                self.dmabuf_seen = true;
                info!("the browser draws on the GPU (linux-dmabuf)");
            }
            let _ = notifier.successful::<State>();
        } else {
            notifier.failed();
        }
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
delegate_dmabuf!(State);
