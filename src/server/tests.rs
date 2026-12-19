use super::{InnerServerState, NoConnection, ServerState, WindowDims, selection::Clipboard};
use crate::server::selection::{Primary, SelectionType};
use crate::xstate::{SetState, WinSize, WmName};
use crate::{XConnection, timespec_from_millis};
use rustix::event::{PollFd, PollFlags, poll};
use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use testwl::{SendDataForMimeFn, SurfaceRole};
use wayland_client::{
    Connection, Proxy, WEnum,
    backend::{Backend, ObjectData, ObjectId, WaylandError, protocol::Message},
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_display::WlDisplay,
        wl_keyboard::WlKeyboard,
        wl_output::{self, WlOutput},
        wl_pointer::WlPointer,
        wl_region::WlRegion,
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
        wl_touch::{self, WlTouch},
    },
};
use wayland_protocols::wp::linux_drm_syncobj::v1::client::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1;
use wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use wayland_protocols::{
    wp::{
        linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        pointer_constraints::zv1::client::{
            zwp_locked_pointer_v1::ZwpLockedPointerV1,
            zwp_pointer_constraints_v1::{self, ZwpPointerConstraintsV1},
        },
        relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
        tablet::zv2::client::{
            zwp_tablet_manager_v2::{self, ZwpTabletManagerV2},
            zwp_tablet_pad_group_v2::{
                self, EVT_RING_OPCODE, EVT_STRIP_OPCODE, ZwpTabletPadGroupV2,
            },
            zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
            zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
            zwp_tablet_pad_v2::{self, EVT_GROUP_OPCODE, ZwpTabletPadV2},
            zwp_tablet_seat_v2::{
                self, EVT_PAD_ADDED_OPCODE, EVT_TABLET_ADDED_OPCODE, EVT_TOOL_ADDED_OPCODE,
                ZwpTabletSeatV2,
            },
            zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
            zwp_tablet_v2::{self, ZwpTabletV2},
        },
    },
    xdg::{
        shell::server::{xdg_positioner, xdg_toplevel},
        xdg_output::zv1::client::{
            zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
            zxdg_output_v1::{self, ZxdgOutputV1},
        },
    },
    xwayland::shell::v1::client::{
        xwayland_shell_v1::XwaylandShellV1, xwayland_surface_v1::XwaylandSurfaceV1,
    },
};
use wayland_server::{Display, Resource, protocol as s_proto};
use wl_drm::client::wl_drm::WlDrm;
use xcb::x::{self, Window};

use xcb::XidNew;

macro_rules! with_optional {
    (
        $( #[$attr:meta] )?
        struct $name:ident$(<$($lifetimes:lifetime),+>)? {
            $(
                $field:ident: $type:ty
            ),+$(,)?
        } => $name_optional:ident
    ) => {
        $( #[$attr] )?
        struct $name$(<$($lifetimes),+>)? {
            $(
                $field: $type
            ),+
        }

        #[derive(Default)]
        struct $name_optional {
            $(
                $field: Option<$type>
            ),+
        }

        impl From<$name_optional> for $name {
            fn from(opt: $name_optional) -> Self {
                Self {
                    $(
                        $field: opt.$field.expect(concat!("uninitialized field ", stringify!($field)))
                    ),+
                }
            }
        }
    }
}

with_optional! {

struct Compositor {
    compositor: TestObject<WlCompositor>,
    shm: TestObject<WlShm>,
    shell: TestObject<XwaylandShellV1>,
    seat: TestObject<WlSeat>,
    tablet_man: TestObject<ZwpTabletManagerV2>,
    pointer_constraints: TestObject<ZwpPointerConstraintsV1>,
} => CompositorOptional

}

impl Compositor {
    fn create_surface(&self) -> (TestObject<WlBuffer>, TestObject<WlSurface>) {
        let fd = unsafe { BorrowedFd::borrow_raw(0) };
        let pool = TestObject::<WlShmPool>::from_request(
            &self.shm.obj,
            Req::<WlShm>::CreatePool { fd, size: 1024 },
        );
        let buffer = TestObject::<WlBuffer>::from_request(
            &pool.obj,
            Req::<WlShmPool>::CreateBuffer {
                offset: 0,
                width: 10,
                height: 10,
                stride: 1,
                format: WEnum::Value(Format::Xrgb8888A8),
            },
        );
        let surface = TestObject::<WlSurface>::from_request(
            &self.compositor.obj,
            Req::<WlCompositor>::CreateSurface {},
        );
        surface
            .send_request(Req::<WlSurface>::Attach {
                buffer: Some(buffer.obj.clone()),
                x: 0,
                y: 0,
            })
            .unwrap();

        (buffer, surface)
    }

    fn create_region(&self) -> TestObject<WlRegion> {
        TestObject::<WlRegion>::from_request(
            &self.compositor.obj,
            Req::<WlCompositor>::CreateRegion {},
        )
    }
}

#[derive(Debug, Default)]
struct WindowData {
    mapped: bool,
    fullscreen: bool,
    dims: WindowDims,
}
#[derive(Default)]
struct FakeXConnection {
    focused_window: Option<Window>,
    send_take_focus_window: Option<Window>,
    windows: HashMap<Window, WindowData>,
    set_window_dims_counter: usize,
}

impl FakeXConnection {
    #[track_caller]
    fn window_mut(&mut self, window: Window) -> &mut WindowData {
        self.windows
            .get_mut(&window)
            .unwrap_or_else(|| panic!("Unknown window: {window:?}"))
    }

    #[track_caller]
    fn window(&self, window: Window) -> &WindowData {
        self.windows
            .get(&window)
            .unwrap_or_else(|| panic!("Unknown window: {window:?}"))
    }
}

type FakeX11Selection = Vec<testwl::PasteData>;
impl crate::X11Selection for Vec<testwl::PasteData> {
    fn mime_types(&self) -> Vec<&str> {
        self.iter().map(|data| data.mime_type.as_str()).collect()
    }

    fn write_to(
        &self,
        mime: &str,
        mut pipe: smithay_client_toolkit::data_device_manager::WritePipe,
    ) {
        let data = self
            .iter()
            .find(|data| data.mime_type == mime)
            .unwrap_or_else(|| panic!("Couldn't find mime type {mime}"));
        pipe.write_all(&data.data)
            .expect("Couldn't write paste data");
    }
}

impl super::XConnection for FakeXConnection {
    type X11Selection = FakeX11Selection;
    #[track_caller]
    fn close_window(&mut self, window: Window) {
        log::debug!("closing window {window:?}");
        self.window_mut(window).mapped = false;
    }

    #[track_caller]
    fn set_fullscreen(&mut self, window: xcb::x::Window, fullscreen: bool) {
        self.window_mut(window).fullscreen = fullscreen;
    }

    #[track_caller]
    fn set_window_dims(&mut self, window: Window, state: super::PendingSurfaceState) -> bool {
        assert!(state.width > 0);
        assert!(state.height > 0);
        self.window_mut(window).dims = WindowDims {
            x: state.x as _,
            y: state.y as _,
            width: state.width as _,
            height: state.height as _,
        };
        self.set_window_dims_counter += 1;
        true
    }

    #[track_caller]
    fn focus_window(&mut self, window: Window, _output_name: Option<String>) {
        assert!(
            self.windows.contains_key(&window),
            "Unknown window: {window:?}"
        );
        self.focused_window = window.into();
    }

    #[track_caller]
    fn send_take_focus(&mut self, window: x::Window) {
        assert!(
            self.windows.contains_key(&window),
            "Unknown window: {window:?}"
        );
        self.send_take_focus_window = window.into();
    }

    fn raise_to_top(&mut self, window: Window) {
        assert!(
            self.windows.contains_key(&window),
            "Unknown window: {window:?}"
        );
    }

    fn unmap_window(&mut self, _: x::Window) {
        todo!()
    }
}

type EarlyTestFixture = TestFixture<NoConnection<FakeX11Selection>>;

struct TestFixture<C: XConnection> {
    testwl: testwl::Server,
    satellite: ServerState<C>,
    /// Our connection to satellite - i.e., where Xwayland sends requests to
    xwls_connection: Arc<Connection>,
    /// Satellite's display - must dispatch this for our server state to advance
    xwls_display: Display<InnerServerState<C::X11Selection>>,
    surface_serial: u64,
    registry: TestObject<WlRegistry>,
}

static INIT: std::sync::Once = std::sync::Once::new();

struct PopupBuilder {
    window: Window,
    parent_window: Window,
    parent_surface: testwl::SurfaceId,
    dims: WindowDims,
    scale: f64,
    check_size_and_pos: bool,
}

impl PopupBuilder {
    fn new(window: Window, parent_window: Window, parent_surface: testwl::SurfaceId) -> Self {
        Self {
            window,
            parent_window,
            parent_surface,
            dims: WindowDims {
                x: 0,
                y: 0,
                width: 50,
                height: 50,
            },
            scale: 1.0,
            check_size_and_pos: true,
        }
    }

    fn x(mut self, x: i16) -> Self {
        self.dims.x = x;
        self
    }

    fn y(mut self, y: i16) -> Self {
        self.dims.y = y;
        self
    }

    fn width(mut self, width: u16) -> Self {
        self.dims.width = width;
        self
    }

    fn height(mut self, height: u16) -> Self {
        self.dims.height = height;
        self
    }

    fn check_size_and_pos(mut self, check: bool) -> Self {
        self.check_size_and_pos = check;
        self
    }

    fn scale(mut self, scale: impl Into<f64>) -> Self {
        self.scale = scale.into();
        self
    }
}

trait PreConnectFn: Sized {
    fn call(self, _: &mut testwl::Server) {}
}
impl<F: FnOnce(&mut testwl::Server)> PreConnectFn for F {
    fn call(self, server: &mut testwl::Server) {
        self(server);
    }
}
impl PreConnectFn for () {}

struct SetupOptions<F> {
    pre_connect: Option<F>,
    base_scale: Option<f64>,
}

impl<F: PreConnectFn> SetupOptions<F> {
    fn pre_connect(pre_connect: F) -> Self {
        Self {
            pre_connect: Some(pre_connect),
            base_scale: None,
        }
    }
}

impl Default for SetupOptions<()> {
    fn default() -> Self {
        Self {
            pre_connect: None,
            base_scale: None,
        }
    }
}

impl EarlyTestFixture {
    fn new_early_with_options<F: PreConnectFn>(options: SetupOptions<F>) -> Self {
        INIT.call_once(|| {
            pretty_env_logger::env_logger::builder()
                .is_test(true)
                .filter_level(log::LevelFilter::Trace)
                .init()
        });

        let (client_s, server_s) = UnixStream::pair().unwrap();
        let mut testwl = testwl::Server::new(true);
        if let Some(pre_connect) = options.pre_connect {
            pre_connect.call(&mut testwl);
        }
        let display = Display::new().unwrap();
        testwl.connect(server_s);
        // Handle initial globals roundtrip setup requirement
        let thread = std::thread::spawn(move || {
            let mut pollfd = [PollFd::from_borrowed_fd(testwl.poll_fd(), PollFlags::IN)];
            let timeout = timespec_from_millis(1000);
            if poll(&mut pollfd, Some(&timeout)).unwrap() == 0 {
                panic!("Did not get events for testwl!");
            }
            testwl.dispatch();
            testwl
        });

        let (fake_client, xwls_server) = UnixStream::pair().unwrap();
        let satellite = ServerState::new(
            display.handle(),
            Some(client_s),
            xwls_server,
            options.base_scale.is_some(),
            options.base_scale,
        );
        let testwl = thread.join().unwrap();

        let xwls_connection = Connection::from_socket(fake_client).unwrap();
        let registry = TestObject::<WlRegistry>::from_request(
            &xwls_connection.display(),
            Req::<WlDisplay>::GetRegistry {},
        );

        let mut f = EarlyTestFixture {
            testwl,
            satellite,
            xwls_connection: xwls_connection.into(),
            xwls_display: display,
            surface_serial: 1,
            registry,
        };
        f.run();
        f
    }

    fn upgrade_connection(self, connection: FakeXConnection) -> TestFixture<FakeXConnection> {
        TestFixture {
            testwl: self.testwl,
            satellite: self.satellite.upgrade_connection(connection),
            xwls_connection: self.xwls_connection,
            xwls_display: self.xwls_display,
            surface_serial: self.surface_serial,
            registry: self.registry,
        }
    }
}

impl<C: XConnection> TestFixture<C> {
    fn compositor(&mut self) -> Compositor {
        let mut ret = CompositorOptional::default();
        let events = std::mem::take(&mut *self.registry.data.events.lock().unwrap());
        assert!(!events.is_empty());

        fn bind<T: Proxy + Sync + Send + 'static>(
            registry: &TestObject<WlRegistry>,
            name: u32,
            version: u32,
        ) -> TestObject<T>
        where
            T::Event: Sync + Send + std::fmt::Debug,
        {
            TestObject::from_request(
                &registry.obj,
                Req::<WlRegistry>::Bind {
                    name,
                    id: (T::interface(), version),
                },
            )
        }

        for event in events {
            if let Ev::<WlRegistry>::Global {
                name,
                interface,
                version,
            } = event
            {
                macro_rules! bind {
                    ($field:ident) => {
                        ret.$field = Some(bind(&self.registry, name, version))
                    };
                }

                match interface {
                    x if x == WlCompositor::interface().name => bind!(compositor),
                    x if x == WlShm::interface().name => bind!(shm),
                    x if x == XwaylandShellV1::interface().name => bind!(shell),
                    x if x == WlSeat::interface().name => bind!(seat),
                    x if x == ZwpTabletManagerV2::interface().name => bind!(tablet_man),
                    x if x == ZwpPointerConstraintsV1::interface().name => {
                        bind!(pointer_constraints)
                    }
                    _ => {}
                }
            }
        }

        // Activate keyboard for focus.
        TestObject::<WlKeyboard>::from_request(
            &ret.seat.as_ref().expect("Seat global missing").obj,
            wl_seat::Request::GetKeyboard {},
        );

        ret.into()
    }

    /// Cascade our requests/events through satellite and testwl
    fn run(&mut self) {
        // Flush our requests to satellite
        self.xwls_connection.flush().unwrap();

        // Have satellite dispatch our requests
        self.xwls_display
            .dispatch_clients(&mut *self.satellite)
            .unwrap();
        self.xwls_display.flush_clients().unwrap();

        // Dispatch any clientside requests
        self.satellite.run();

        // Have testwl dispatch the clientside requests
        self.testwl.dispatch();

        // Handle clientside events
        self.satellite.handle_clientside_events();

        self.testwl.dispatch();

        // Get our events
        let res = self.xwls_connection.prepare_read().unwrap().read();
        if res.is_err()
            && matches!(res, Err(WaylandError::Io(ref e)) if e.kind() != std::io::ErrorKind::WouldBlock)
        {
            panic!("Read failed: {res:?}")
        }
    }

    fn new_output(
        &mut self,
        x: i32,
        y: i32,
    ) -> (
        TestObject<WlOutput>,
        wayland_server::protocol::wl_output::WlOutput,
    ) {
        self.testwl.new_output();
        self.run();
        self.run();
        let mut events = std::mem::take(&mut *self.registry.data.events.lock().unwrap());
        assert_eq!(events.len(), 1);
        let event = events.pop().unwrap();
        let Ev::<WlRegistry>::Global {
            name,
            interface,
            version,
        } = event
        else {
            panic!("Unexpected event: {event:?}");
        };

        assert_eq!(interface, WlOutput::interface().name);
        let output = TestObject::<WlOutput>::from_request(
            &self.registry.obj,
            Req::<WlRegistry>::Bind {
                name,
                id: (WlOutput::interface(), version),
            },
        );
        self.run();
        self.run();
        (output, self.testwl.finalize_output(x, y))
    }

    fn remove_output(&mut self, output_s: wayland_server::protocol::wl_output::WlOutput) {
        self.testwl.remove_output(output_s);
        self.run();
        self.run();
        let mut events = std::mem::take(&mut *self.registry.data.events.lock().unwrap());
        assert_eq!(events.len(), 1);
        let event = events.pop().unwrap();
        let Ev::<WlRegistry>::GlobalRemove { .. } = event else {
            panic!("Unexpected event: {event:?}");
        };
    }
}

impl TestFixture<FakeXConnection> {
    fn new_with_options<F: PreConnectFn>(options: SetupOptions<F>) -> Self {
        EarlyTestFixture::new_early_with_options(options)
            .upgrade_connection(FakeXConnection::default())
    }

    fn new() -> Self {
        Self::new_with_options(SetupOptions::default())
    }

    fn new_pre_connect(pre_connect: impl FnOnce(&mut testwl::Server)) -> Self {
        Self::new_with_options(SetupOptions::pre_connect(pre_connect))
    }

    fn new_with_compositor() -> (Self, Compositor) {
        let mut f = Self::new();
        let compositor = f.compositor();
        (f, compositor)
    }

    fn connection(&self) -> &FakeXConnection {
        &self.satellite.connection
    }

    fn object_data<P>(&self, obj: &P) -> Arc<TestObjectData<P>>
    where
        P: Proxy + Send + Sync + 'static,
        P::Event: Send + Sync + std::fmt::Debug,
    {
        self.xwls_connection
            .get_object_data(obj.id())
            .unwrap()
            .downcast_arc::<TestObjectData<P>>()
            .unwrap()
    }

    fn enable_xdg_output(&mut self) -> TestObject<ZxdgOutputManagerV1> {
        self.testwl.enable_xdg_output_manager();
        self.run();
        self.run();

        let mut events = std::mem::take(&mut *self.registry.data.events.lock().unwrap());
        assert_eq!(
            events.len(),
            1,
            "Unexpected number of global events after enabling xdg output"
        );
        let event = events.pop().unwrap();
        let Ev::<WlRegistry>::Global {
            name,
            interface,
            version,
        } = event
        else {
            panic!("Unexpected event: {event:?}");
        };

        assert_eq!(interface, ZxdgOutputManagerV1::interface().name);
        let man = TestObject::<ZxdgOutputManagerV1>::from_request(
            &self.registry.obj,
            Req::<WlRegistry>::Bind {
                name,
                id: (ZxdgOutputManagerV1::interface(), version),
            },
        );
        self.run();
        man
    }

    fn create_xdg_output(
        &mut self,
        man: &TestObject<ZxdgOutputManagerV1>,
        output: WlOutput,
    ) -> TestObject<ZxdgOutputV1> {
        let xdg = TestObject::<ZxdgOutputV1>::from_request(
            &man.obj,
            zxdg_output_manager_v1::Request::GetXdgOutput { output },
        );
        self.run();
        self.run();
        xdg
    }

    fn register_window(&mut self, window: Window, data: WindowData) {
        self.satellite.connection.windows.insert(window, data);
    }

    fn new_window(&mut self, window: Window, override_redirect: bool, data: WindowData) {
        let dims = data.dims;
        self.register_window(window, data);
        self.satellite
            .new_window(window, override_redirect, dims, None);
    }

    fn map_window(
        &mut self,
        comp: &Compositor,
        window: Window,
        surface: &WlSurface,
        buffer: &TestObject<WlBuffer>,
    ) {
        self.satellite.map_window(window);
        self.associate_window(comp, window, surface);
        self.run();
        surface
            .send_request(Req::<WlSurface>::Attach {
                buffer: Some(buffer.obj.clone()),
                x: 0,
                y: 0,
            })
            .unwrap();
    }

    fn associate_window(&mut self, comp: &Compositor, window: Window, surface: &WlSurface) {
        let xwl = TestObject::<XwaylandSurfaceV1>::from_request(
            &comp.shell.obj,
            Req::<XwaylandShellV1>::GetXwaylandSurface {
                surface: surface.clone(),
            },
        );

        let serial = self.surface_serial;
        let serial_lo = (serial & 0xFF) as u32;
        let serial_hi = ((serial >> 8) & 0xFF) as u32;
        self.surface_serial += 1;

        xwl.send_request(Req::<XwaylandSurfaceV1>::SetSerial {
            serial_lo,
            serial_hi,
        })
        .unwrap();
        self.satellite
            .set_window_serial(window, [serial_lo, serial_hi]);
    }

    #[track_caller]
    fn check_new_surface(&mut self) -> testwl::SurfaceId {
        let id = self
            .testwl
            .last_created_surface_id()
            .expect("Surface not created");
        assert!(self.testwl.get_surface_data(id).is_some());
        id
    }

    fn create_toplevel(
        &mut self,
        comp: &Compositor,
        window: Window,
    ) -> (TestObject<WlSurface>, testwl::SurfaceId) {
        let (buffer, surface) = comp.create_surface();

        let data = WindowData {
            mapped: true,
            dims: WindowDims {
                x: 0,
                y: 0,
                width: 50,
                height: 50,
            },
            fullscreen: false,
        };

        self.new_window(window, false, data);
        self.map_window(comp, window, &surface.obj, &buffer);
        self.run();
        let id = self.check_new_surface();

        {
            let surface_data = self.testwl.get_surface_data(id).unwrap();
            assert!(
                surface_data.surface
                    == self
                        .testwl
                        .get_object::<s_proto::wl_surface::WlSurface>(id)
                        .unwrap()
            );
            assert!(surface_data.buffer.is_none());
            assert!(
                matches!(surface_data.role, Some(testwl::SurfaceRole::Toplevel(_))),
                "surface role: {:?}",
                surface_data.role
            );
        }

        self.testwl
            .configure_toplevel(id, 100, 100, vec![xdg_toplevel::State::Activated]);
        self.testwl.focus_toplevel(id);
        self.run();

        {
            let surface_data = self.testwl.get_surface_data(id).unwrap();
            assert!(surface_data.buffer.is_some());
        }

        let scale = self.satellite.global_scale;
        let expected_width = (100.0 * scale).round() as u16;
        let expected_height = (100.0 * scale).round() as u16;

        let win_data = self.connection().windows.get(&window).map(|d| &d.dims);
        assert!(
            matches!(
                win_data,
                Some(&super::WindowDims {
                    x: 0,
                    y: 0,
                    width,
                    height
                }) if width == expected_width && height == expected_height
            ),
            "Incorrect window geometry: {win_data:?}"
        );

        (surface, id)
    }

    #[track_caller]
    fn create_popup(
        &mut self,
        comp: &Compositor,
        builder: PopupBuilder,
    ) -> (TestObject<WlSurface>, testwl::SurfaceId) {
        let (buffer, surface) = comp.create_surface();
        let PopupBuilder {
            window,
            parent_window,
            parent_surface,
            dims,
            scale,
            check_size_and_pos,
        } = builder;

        let data = WindowData {
            mapped: true,
            dims,
            fullscreen: false,
        };
        self.new_window(window, true, data);
        self.map_window(comp, window, &surface.obj, &buffer);
        self.run();

        let popup_id = self.check_new_surface();
        assert_ne!(popup_id, parent_surface);

        {
            let surface_data = self.testwl.get_surface_data(popup_id).unwrap();
            assert!(
                surface_data.surface
                    == self
                        .testwl
                        .get_object::<s_proto::wl_surface::WlSurface>(popup_id)
                        .unwrap()
            );
            assert!(surface_data.buffer.is_none());
            assert!(
                matches!(surface_data.role, Some(testwl::SurfaceRole::Popup(_))),
                "surface was not a popup (role: {:?})",
                surface_data.role
            );

            let parent_xdg = &self
                .testwl
                .get_surface_data(parent_surface)
                .unwrap()
                .xdg()
                .surface;
            assert_eq!(surface_data.popup().parent.id(), parent_xdg.id());

            let pos = &surface_data.popup().positioner_state;
            if check_size_and_pos {
                assert_eq!(
                    pos.size.as_ref().unwrap(),
                    &testwl::Vec2 {
                        x: (dims.width as f64 / scale).round().max(1.0) as i32,
                        y: (dims.height as f64 / scale).round().max(1.0) as i32
                    }
                );

                let parent_win = &self.connection().windows[&parent_window];
                assert_eq!(
                    pos.anchor_rect.as_ref().unwrap(),
                    &testwl::Rect {
                        size: testwl::Vec2 {
                            x: (parent_win.dims.width as f64 / scale).round().max(1.0) as i32,
                            y: (parent_win.dims.height as f64 / scale).round().max(1.0) as i32
                        },
                        offset: testwl::Vec2::default()
                    }
                );
                assert_eq!(
                    pos.offset,
                    testwl::Vec2 {
                        x: ((dims.x - parent_win.dims.x) as f64 / scale).round() as i32,
                        y: ((dims.y - parent_win.dims.y) as f64 / scale).round() as i32
                    }
                );
            }
            assert_eq!(pos.anchor, xdg_positioner::Anchor::TopLeft);
            assert_eq!(pos.gravity, xdg_positioner::Gravity::BottomRight);
        }

        self.testwl.configure_popup(popup_id);
        self.run();

        {
            let surface_data = self.testwl.get_surface_data(popup_id).unwrap();
            assert!(surface_data.buffer.is_some());
        }

        (surface, popup_id)
    }

    #[track_caller]
    fn setup_popup_focus_case(
        &mut self,
        comp: &Compositor,
        override_redirect: bool,
        accepts_input: bool,
        take_focus: bool,
    ) -> (Window, Window) {
        let win_toplevel = Window::new(1);
        self.create_toplevel(comp, win_toplevel);

        let win_popup = Window::new(2);
        let (buffer, surface) = comp.create_surface();
        let data = WindowData {
            mapped: true,
            dims: WindowDims {
                x: 10,
                y: 20,
                width: 100,
                height: 50,
            },
            fullscreen: false,
        };
        self.new_window(win_popup, override_redirect, data);
        if !override_redirect {
            self.satellite
                .set_window_role(win_popup, crate::xstate::WindowRole::Popup);
        }

        self.satellite.set_win_hints(
            win_popup,
            super::WmHints {
                window_group: None,
                accepts_input,
            },
        );
        if take_focus {
            self.satellite.set_take_focus(win_popup, true);
        }
        self.map_window(comp, win_popup, &surface.obj, &buffer);
        self.run();

        let popup_id = self.check_new_surface();
        self.testwl.configure_popup(popup_id);
        self.run();

        (win_toplevel, win_popup)
    }

    #[track_caller]
    fn assert_window_dimensions(
        &self,
        window: x::Window,
        surface_id: testwl::SurfaceId,
        dims: WindowDims,
    ) {
        let data = self.testwl.get_surface_data(surface_id).unwrap();
        match data.role {
            Some(SurfaceRole::Popup(_)) => {
                assert_eq!(
                    data.popup().positioner_state.size,
                    Some(testwl::Vec2 {
                        x: dims.width as _,
                        y: dims.height as _
                    })
                );
                let win_data = &self.connection().windows[&window];
                assert_eq!(win_data.dims, dims);
            }
            Some(SurfaceRole::Toplevel(_)) => {
                let win_data = self
                    .satellite
                    .windows
                    .get(&window)
                    .copied()
                    .and_then(|id| {
                        let d = self.satellite.world.entity(id).unwrap();
                        d.get::<&crate::server::WindowData>()
                    })
                    .unwrap();
                assert_eq!(win_data.attrs.dims, dims);

                let viewport = data.viewport.as_ref().expect("Missing viewport");
                assert_eq!(viewport.width, dims.width as _);
                assert_eq!(viewport.height, dims.height as _);
            }
            ref e => {
                panic!("tried to assert dimensions of something not a toplevel or popup: {e:?}",);
            }
        }
    }

    fn reconfigure_window(&mut self, window: Window, dims: WindowDims, override_redirect: bool) {
        self.satellite.connection.window_mut(window).dims = dims;
        self.satellite
            .reconfigure_window(x::ConfigureNotifyEvent::new(
                window,
                window,
                x::WINDOW_NONE,
                dims.x,
                dims.y,
                dims.width,
                dims.height,
                0,
                override_redirect,
            ));
    }
}

struct TestObjectData<T: Proxy> {
    events: Mutex<Vec<T::Event>>,
    last_event_index: AtomicUsize,
    _phantom: std::marker::PhantomData<T>,
}

impl<T: Proxy> Default for TestObjectData<T> {
    fn default() -> Self {
        Self {
            events: Default::default(),
            last_event_index: AtomicUsize::new(0),
            _phantom: Default::default(),
        }
    }
}

impl<T: Proxy + Send + Sync + 'static> ObjectData for TestObjectData<T>
where
    T::Event: Send + Sync + std::fmt::Debug,
{
    fn event(
        self: Arc<Self>,
        backend: &Backend,
        msg: Message<ObjectId, std::os::fd::OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        fn obj_data<T>() -> Arc<dyn ObjectData>
        where
            T: Proxy + Send + Sync + 'static,
            T::Event: Send + Sync + std::fmt::Debug,
        {
            Arc::new(TestObjectData::<T>::default())
        }

        let new_data = match (msg.sender_id.interface().name, msg.opcode) {
            (x, opcode) if x == ZwpTabletSeatV2::interface().name => match opcode {
                EVT_TABLET_ADDED_OPCODE => Some(obj_data::<ZwpTabletV2>()),
                EVT_TOOL_ADDED_OPCODE => Some(obj_data::<ZwpTabletToolV2>()),
                EVT_PAD_ADDED_OPCODE => Some(obj_data::<ZwpTabletPadV2>()),
                _ => None,
            },
            (x, EVT_GROUP_OPCODE) if x == ZwpTabletPadV2::interface().name => {
                Some(obj_data::<ZwpTabletPadGroupV2>())
            }
            (x, opcode) if x == ZwpTabletPadGroupV2::interface().name => match opcode {
                EVT_RING_OPCODE => Some(obj_data::<ZwpTabletPadRingV2>()),
                EVT_STRIP_OPCODE => Some(obj_data::<ZwpTabletPadStripV2>()),
                _ => None,
            },
            _ => None,
        };
        let connection = Connection::from_backend(backend.clone());
        let event = T::parse_event(&connection, msg).unwrap().1;
        // Preserve ordering across objects, e.g. xdg-output and wl_output.
        static EVENT_INDEX: AtomicUsize = AtomicUsize::new(1);
        self.last_event_index.store(
            EVENT_INDEX.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.events.lock().unwrap().push(event);
        new_data
    }

    fn destroyed(&self, _: ObjectId) {}
}

struct TestObject<T: Proxy> {
    obj: T,
    data: Arc<TestObjectData<T>>,
}

impl<T: Proxy> std::ops::Deref for TestObject<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.obj
    }
}

impl<T: Proxy + Sync + Send + 'static> TestObject<T>
where
    T::Event: Sync + Send + std::fmt::Debug,
{
    fn from_request<P: Proxy>(object: &P, request: P::Request<'_>) -> Self {
        let data = Arc::<TestObjectData<T>>::default();
        let obj: T = P::send_constructor(object, request, data.clone()).unwrap();
        Self { obj, data }
    }
}

type Req<'a, T> = <T as Proxy>::Request<'a>;
type Ev<T> = <T as Proxy>::Event;

// Matches Xwayland flow.
#[test]
fn toplevel_flow() {
    let (mut f, compositor) = TestFixture::new_with_compositor();

    let window = Window::new(1);
    let (surface, testwl_id) = f.create_toplevel(&compositor, window);
    {
        let surface_data = f.testwl.get_surface_data(testwl_id).unwrap();
        assert!(surface_data.buffer.is_some());
    }

    f.testwl.close_toplevel(testwl_id);
    f.run();

    assert!(!f.satellite.connection.windows[&window].mapped);

    assert!(
        f.testwl.get_surface_data(testwl_id).is_some(),
        "Surface should still exist for closed toplevel"
    );
    assert!(surface.obj.is_alive());

    // For some reason, we can get two UnmapNotify events
    // https://tronche.com/gui/x/icccm/sec-4.html#s-4.1.4
    f.satellite.unmap_window(window);
    f.satellite.unmap_window(window);
    f.satellite.destroy_window(window);
    surface.obj.destroy();
    f.run();

    assert!(f.testwl.get_surface_data(testwl_id).is_none());
}

#[test]
fn popup_flow_simple() {
    let (mut f, compositor) = TestFixture::new_with_compositor();

    let win_toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&compositor, win_toplevel);

    let win_popup = Window::new(2);
    let (popup_surface, popup_id) = f.create_popup(
        &compositor,
        PopupBuilder::new(win_popup, win_toplevel, toplevel_id),
    );

    f.satellite.unmap_window(win_popup);
    f.satellite.destroy_window(win_popup);
    popup_surface.obj.destroy();
    f.run();

    assert!(f.testwl.get_surface_data(popup_id).is_none());
}

#[test]
fn pass_through_globals() {
    use wayland_client::protocol::wl_output::WlOutput;

    let mut f = TestFixture::new();
    f.testwl.new_output();
    f.testwl.enable_xdg_output_manager();
    f.run();
    f.run();

    const fn check<T: Proxy>() {}

    macro_rules! globals_struct {
        ($($field:ident),+) => {
            $( check::<$field>(); )+
            #[derive(Default)]
            #[allow(non_snake_case)]
            struct SupportedGlobals {
                $( $field: bool ),+
            }

            impl SupportedGlobals {
                fn check_globals(&self) {
                    $( assert!(self.$field, "Missing global {}", stringify!($field)); )+
                }

                fn global_found(&mut self, interface: String) {
                    match interface {
                        $(
                            x if x == $field::interface().name => {
                                self.$field = true;
                            }
                        )+
                        _ => panic!("Found an unhandled global: {interface}")
                    }
                }
            }
        }
    }

    // New globals need to be added here and in testwl.
    globals_struct! {
        WlCompositor,
        WlShm,
        WlOutput,
        WlSeat,
        ZwpLinuxDmabufV1,
        ZwpRelativePointerManagerV1,
        ZxdgOutputManagerV1,
        WlDrm,
        ZwpPointerConstraintsV1,
        XwaylandShellV1,
        ZwpTabletManagerV2,
        WpLinuxDrmSyncobjManagerV1
    }

    let mut globals = SupportedGlobals::default();
    f.run();
    let events = std::mem::take(&mut *f.registry.data.events.lock().unwrap());
    assert!(!events.is_empty());
    for event in events {
        let Ev::<WlRegistry>::Global { interface, .. } = event else {
            unreachable!();
        };

        globals.global_found(interface);
    }

    globals.check_globals();
}

#[test]
fn last_activated_toplevel_is_focused() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win1 = Window::new(1);

    let (_surface1, id1) = f.create_toplevel(&comp, win1);
    assert_eq!(
        f.connection().focused_window,
        Some(win1),
        "new toplevel's window is not focused"
    );

    let win2 = Window::new(2);
    let _data2 = f.create_toplevel(&comp, win2);
    assert_eq!(
        f.connection().focused_window,
        Some(win2),
        "toplevel focus did not switch"
    );

    f.testwl.configure_toplevel(id1, 100, 100, vec![]);
    f.run();
    assert_eq!(
        f.connection().focused_window,
        Some(win2),
        "toplevel focus did not stay the same"
    );
}

#[test]
fn popup_window_changes_surface() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let t_win = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, t_win);

    let win = Window::new(2);
    let (surface, old_id) = f.create_popup(&comp, PopupBuilder::new(win, t_win, toplevel_id));

    f.satellite.unmap_window(win);
    surface.obj.destroy();
    f.run();

    assert!(f.testwl.get_surface_data(old_id).is_none());

    let (_, surface) = comp.create_surface();
    f.run();
    let id = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created");

    assert_ne!(old_id, id);
    assert!(f.testwl.get_surface_data(id).is_some());

    f.satellite.map_window(win);
    f.associate_window(&comp, win, &surface.obj);
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(data.popup().popup.is_alive());

    f.testwl.configure_popup(id);
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(data.popup().popup.is_alive());
}

#[test]
fn override_redirect_window_after_toplevel_close() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win1 = Window::new(1);
    let (obj, first) = f.create_toplevel(&comp, win1);
    f.testwl.close_toplevel(first);
    f.run();

    f.satellite.unmap_window(win1);
    f.satellite.destroy_window(win1);
    obj.obj.destroy();
    f.run();

    assert!(f.testwl.get_surface_data(first).is_none());

    let win2 = Window::new(2);
    let (buffer, surface) = comp.create_surface();
    f.new_window(win2, true, WindowData::default());
    f.map_window(&comp, win2, &surface.obj, &buffer);
    let second = f.check_new_surface();
    let data = f.testwl.get_surface_data(second).unwrap();
    assert!(
        matches!(data.role, Some(testwl::SurfaceRole::Toplevel(_))),
        "wrong role: {:?}",
        data.role
    )
}

#[test]
fn fullscreen() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    f.satellite.set_fullscreen(win, SetState::Add);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        data.toplevel()
            .states
            .contains(&xdg_toplevel::State::Fullscreen)
    );

    f.satellite.set_fullscreen(win, SetState::Remove);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        !data
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Fullscreen)
    );

    f.satellite.set_fullscreen(win, SetState::Toggle);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        data.toplevel()
            .states
            .contains(&xdg_toplevel::State::Fullscreen)
    );

    f.satellite.set_fullscreen(win, SetState::Toggle);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        !data
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Fullscreen)
    );
}

#[test]
fn window_title_and_class() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    f.satellite
        .set_win_title(win, WmName::WmName("window".into()));
    f.satellite.set_win_class(win, "class".into());
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.toplevel().title, Some("window".into()));
    assert_eq!(data.toplevel().app_id, Some("class".into()));

    f.satellite
        .set_win_title(win, WmName::NetWmName("superwindow".into()));
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.toplevel().title, Some("superwindow".into()));

    f.satellite
        .set_win_title(win, WmName::WmName("shwindow".into()));
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.toplevel().title, Some("superwindow".into()));
}

#[test]
fn window_group_properties() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let prop_win = Window::new(1);
    f.satellite.new_window(
        prop_win,
        false,
        super::WindowDims {
            width: 1,
            height: 1,
            ..Default::default()
        },
        None,
    );
    f.satellite
        .set_win_title(prop_win, WmName::WmName("window".into()));
    f.satellite.set_win_class(prop_win, "class".into());

    let win = Window::new(2);
    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            width: 50,
            height: 50,
            ..Default::default()
        },
        fullscreen: false,
    };

    let (_, surface) = comp.create_surface();
    let dims = data.dims;
    f.register_window(win, data);
    f.satellite.new_window(win, false, dims, None);
    f.satellite.set_win_hints(
        win,
        super::WmHints {
            window_group: Some(prop_win),
            accepts_input: false,
        },
    );
    f.satellite.map_window(win);
    f.associate_window(&comp, win, &surface.obj);
    f.run();

    let id = f.testwl.last_created_surface_id().unwrap();
    let data = f.testwl.get_surface_data(id).unwrap();

    assert_eq!(data.toplevel().title, Some("window".into()));
    assert_eq!(data.toplevel().app_id, Some("class".into()));
}

#[test]
fn splash_window_fixed_size() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();

    let splash = Window::new(1);
    let (buffer, surface) = comp.create_surface();
    let dims = WindowDims {
        x: 0,
        y: 0,
        width: 400,
        height: 300,
    };
    let data = WindowData {
        mapped: false,
        dims,
        fullscreen: false,
    };
    f.new_window(splash, false, data);
    f.satellite
        .set_window_role(splash, crate::xstate::WindowRole::Splash);
    f.map_window(&comp, splash, &surface.obj, &buffer);
    f.run();

    let id = f.testwl.last_created_surface_id().unwrap();
    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(toplevel.min_size, Some(testwl::Vec2 { x: 200, y: 150 }));
    assert_eq!(toplevel.max_size, Some(testwl::Vec2 { x: 200, y: 150 }));
}

trait SelectionTest {
    type SelectionType: SelectionType;
    fn mimes(testwl: &mut testwl::Server) -> Vec<String>;
    fn paste_data(
        testwl: &mut testwl::Server,
        send_data: impl SendDataForMimeFn,
    ) -> Vec<testwl::PasteData>;
    fn create_offer(testwl: &mut testwl::Server, data: Vec<testwl::PasteData>);
}

macro_rules! selection_tests {
    ($name:ident, $selection_type:ty, $get_mime_fn:ident, $get_paste_data_fn:ident, $create_offer_fn:ident) => {
        impl SelectionTest for $selection_type {
            type SelectionType = $selection_type;
            fn mimes(testwl: &mut testwl::Server) -> Vec<String> {
                testwl.$get_mime_fn()
            }
            fn paste_data(
                testwl: &mut testwl::Server,
                send_data: impl SendDataForMimeFn,
            ) -> Vec<testwl::PasteData> {
                testwl.$get_paste_data_fn(send_data)
            }
            fn create_offer(testwl: &mut testwl::Server, data: Vec<testwl::PasteData>) {
                testwl.$create_offer_fn(data);
            }
        }

        mod $name {
            use super::*;
            #[test]
            fn copy_from_x11() {
                super::copy_from_x11::<$selection_type>();
            }

            #[test]
            fn copy_from_wayland() {
                super::copy_from_wayland::<$selection_type>();
            }

            #[test]
            fn x11_then_wayland() {
                super::selection_x11_then_wayland::<$selection_type>();
            }
        }
    };
}

selection_tests!(
    clipboard,
    Clipboard,
    data_source_mimes,
    clipboard_paste_data,
    create_data_offer
);
selection_tests!(
    primary,
    Primary,
    primary_source_mimes,
    primary_paste_data,
    create_primary_offer
);

fn copy_from_x11<T: SelectionTest>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);

    let mimes = std::rc::Rc::new(vec![
        testwl::PasteData {
            mime_type: "text".to_string(),
            data: b"abc".to_vec(),
        },
        testwl::PasteData {
            mime_type: "data".to_string(),
            data: vec![1, 2, 3, 4, 6, 10],
        },
    ]);

    f.satellite.set_selection_source::<T::SelectionType>(&mimes);
    f.run();

    let server_mimes = T::mimes(&mut f.testwl);
    for mime in mimes.iter() {
        assert!(server_mimes.contains(&mime.mime_type));
    }

    let data = T::paste_data(&mut f.testwl, |_, _| {
        f.satellite.run();
        true
    });
    assert_eq!(*mimes, data);
}

fn copy_from_wayland<T: SelectionTest>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlKeyboard>::from_request(&comp.seat.obj, wl_seat::Request::GetKeyboard {});
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);

    let mimes = vec![
        testwl::PasteData {
            mime_type: "text".to_string(),
            data: b"abc".to_vec(),
        },
        testwl::PasteData {
            mime_type: "data".to_string(),
            data: vec![1, 2, 3, 4, 6, 10],
        },
    ];
    T::create_offer(&mut f.testwl, mimes.clone());
    f.run();

    let selection = f
        .satellite
        .new_selection::<T::SelectionType>()
        .expect("No new selection");
    for mime in &mimes {
        let data = std::thread::scope(|s| {
            // receive requires a queue flush - dispatch testwl from another thread
            s.spawn(|| {
                let pollfd = unsafe { BorrowedFd::borrow_raw(f.testwl.poll_fd().as_raw_fd()) };
                let mut pollfd = [PollFd::from_borrowed_fd(pollfd, PollFlags::IN)];
                let timeout = timespec_from_millis(100);
                if poll(&mut pollfd, Some(&timeout)).unwrap() == 0 {
                    panic!("Did not get events for testwl!");
                }
                f.testwl.dispatch();
                while poll(&mut pollfd, Some(&timeout)).unwrap() > 0 {
                    f.testwl.dispatch();
                }
            });
            selection.receive(mime.mime_type.clone(), &f.satellite)
        });
        f.run();
        assert_eq!(data, mime.data);
    }
}

fn selection_x11_then_wayland<T: SelectionTest>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlKeyboard>::from_request(&comp.seat.obj, wl_seat::Request::GetKeyboard {});
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);

    let x11data = std::rc::Rc::new(vec![
        testwl::PasteData {
            mime_type: "text".to_string(),
            data: b"abc".to_vec(),
        },
        testwl::PasteData {
            mime_type: "data".to_string(),
            data: vec![1, 2, 3, 4, 6, 10],
        },
    ]);

    f.satellite
        .set_selection_source::<T::SelectionType>(&x11data);
    f.run();

    let waylanddata = vec![
        testwl::PasteData {
            mime_type: "asdf".to_string(),
            data: b"fdaa".to_vec(),
        },
        testwl::PasteData {
            mime_type: "boing".to_string(),
            data: vec![10, 20, 40, 50],
        },
    ];
    T::create_offer(&mut f.testwl, waylanddata.clone());
    f.run();
    f.run();

    let selection = f
        .satellite
        .new_selection::<T::SelectionType>()
        .expect("No new selection");
    for mime in &waylanddata {
        let data = std::thread::scope(|s| {
            // receive requires a queue flush - dispatch testwl from another thread
            s.spawn(|| {
                let pollfd = unsafe { BorrowedFd::borrow_raw(f.testwl.poll_fd().as_raw_fd()) };
                let mut pollfd = [PollFd::from_borrowed_fd(pollfd, PollFlags::IN)];
                let timeout = timespec_from_millis(100);
                if poll(&mut pollfd, Some(&timeout)).unwrap() == 0 {
                    panic!("Did not get events for testwl!");
                }
                f.testwl.dispatch();
                while poll(&mut pollfd, Some(&timeout)).unwrap() > 0 {
                    f.testwl.dispatch();
                }
            });
            selection.receive(mime.mime_type.clone(), &f.satellite)
        });
        f.run();
        assert_eq!(data, mime.data);
    }
}

#[test]
fn raise_window_on_pointer_event() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let win1 = Window::new(1);
    let (_, id1) = f.create_toplevel(&comp, win1);
    f.testwl.configure_toplevel(id1, 100, 100, vec![]);

    let win2 = Window::new(2);
    let (_, id2) = f.create_toplevel(&comp, win2);
    assert_eq!(f.connection().focused_window, Some(win2));

    f.testwl.move_pointer_to(id2, 0.0, 0.0);
    f.run();
    assert_eq!(f.connection().focused_window, Some(win2));
    assert_eq!(f.satellite.last_hovered, Some(win2));

    f.testwl.move_pointer_to(id1, 0.0, 0.0);
    f.run();
    assert_eq!(f.connection().focused_window, Some(win2));
    assert_eq!(f.satellite.last_hovered, Some(win1));
}

#[test]
fn pointer_button_after_unmap() {
    use s_proto::wl_pointer::ButtonState;

    let (mut f, comp) = TestFixture::new_with_compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);

    // Unmap the window before satellite processes the queued enter and button.
    f.testwl.move_pointer_to(id, 0.0, 0.0);
    let ptr = f.testwl.pointer();
    ptr.button(25, 0, 0x110, ButtonState::Pressed);
    ptr.frame();
    f.testwl.dispatch();
    f.satellite.unmap_window(window);
    f.run();
    f.run();

    let events = pointer.data.events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ev::<WlPointer>::Button { .. }))
    );
}

#[test]
fn override_redirect_choose_hover_window() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let win1 = Window::new(1);
    let (_, id1) = f.create_toplevel(&comp, win1);
    f.testwl.configure_toplevel(id1, 100, 100, vec![]);

    let win2 = Window::new(2);
    let _ = f.create_toplevel(&comp, win2);
    assert_eq!(f.connection().focused_window, Some(win2));

    f.testwl.move_pointer_to(id1, 0.0, 0.0);
    f.run();
    assert_eq!(f.satellite.last_hovered, Some(win1));

    let win3 = Window::new(3);
    let (buffer, surface) = comp.create_surface();
    f.new_window(
        win3,
        true,
        WindowData {
            dims: WindowDims {
                width: 1,
                height: 1,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    f.map_window(&comp, win3, &surface.obj, &buffer);
    f.run();
    let id3 = f.check_new_surface();
    let popup_data = f.testwl.get_surface_data(id3).unwrap();
    let win1_xdg = &f.testwl.get_surface_data(id1).unwrap().xdg().surface;
    assert_eq!(&popup_data.popup().parent, win1_xdg);
}

#[test]
fn popup_override_redirect_never_focused_nor_offered() {
    for accepts_input in [true, false] {
        for take_focus in [false, true] {
            let (mut f, comp) = TestFixture::new_with_compositor();

            let (win_toplevel, _) =
                f.setup_popup_focus_case(&comp, true, accepts_input, take_focus);
            assert_eq!(
                f.connection().focused_window,
                Some(win_toplevel),
                "accepts_input={accepts_input:?} take_focus={take_focus}"
            );
            assert_eq!(
                f.connection().send_take_focus_window,
                None,
                "accepts_input={accepts_input:?} take_focus={take_focus}"
            );
        }
    }
}

#[test]
fn popup_send_take_focus_when_advertised() {
    for accepts_input in [true, false] {
        let (mut f, comp) = TestFixture::new_with_compositor();

        let (win_toplevel, win_popup) = f.setup_popup_focus_case(&comp, false, accepts_input, true);
        assert_eq!(f.connection().focused_window, Some(win_toplevel));
        assert_eq!(f.connection().send_take_focus_window, Some(win_popup));
    }
}

#[test]
fn popup_focus_on_map_with_input_hint() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, win_popup) = f.setup_popup_focus_case(&comp, false, true, false);
    assert_eq!(f.connection().focused_window, Some(win_popup));
}

#[test]
fn popup_no_focus_without_input_hint() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (win_toplevel, _) = f.setup_popup_focus_case(&comp, false, false, false);
    assert_eq!(f.connection().focused_window, Some(win_toplevel));
    assert_eq!(f.connection().send_take_focus_window, None);
}

#[track_caller]
fn check_output_position_event(output: &TestObject<WlOutput>, pos: (i32, i32)) {
    let mut geo = None;
    let mut done = false;
    let events = std::mem::take(&mut *output.data.events.lock().unwrap());
    log::debug!("events: {events:?}");
    for event in events {
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                geo = Some((x, y));
            }
            wl_output::Event::Done => {
                done = true;
            }
            _ => {}
        }
    }
    assert!(done, "Did not receive a done event");
    let Some(geo) = geo else {
        panic!("Did not receive any geometry events");
    };
    assert_eq!(geo, pos);
}

#[track_caller]
fn check_output_position_event_xdg(
    xdg_out: &TestObject<ZxdgOutputV1>,
    out: &TestObject<WlOutput>,
    pos: (i32, i32),
    goo_updated: bool,
) {
    let mut done = false;
    let events = std::mem::take(&mut *xdg_out.data.events.lock().unwrap())
        .into_iter()
        .rev();
    for event in events {
        if let zxdg_output_v1::Event::LogicalPosition { x, y } = event {
            assert_eq!(pos, (x, y));
            done = true;
            break;
        }
    }
    assert!(done, "Did not get zxdg_output_v1 logical_position");
    let events = std::mem::take(&mut *out.data.events.lock().unwrap());
    assert_eq!(
        events
            .into_iter()
            .filter(|e| matches!(*e, wl_output::Event::Done))
            .count(),
        goo_updated as usize,
        "Did not get expected wl_output done event"
    );
}

#[test]
fn output_offset_one_output() {
    // If there is only one output, that output is always positioned at 0x0
    let (mut f, _) = TestFixture::new_with_compositor();
    let (output_obj, output) = f.new_output(0, 0);
    f.run();
    f.run();
    check_output_position_event(&output_obj, (0, 0));

    f.testwl.move_output(&output, 500, 100);
    f.run();
    f.run();
    check_output_position_event(&output_obj, (0, 0));

    f.testwl.move_output(&output, -500, -100);
    f.run();
    f.run();
    check_output_position_event(&output_obj, (0, 0));
}

#[test]
fn output_offset_multi_output() {
    // With multiple outputs, the top-most output is on the X-axis, the left-most output is on the
    // Y-axis, and they always maintain relative positioning.
    let (mut f, _) = TestFixture::new_with_compositor();

    let (output_obj_1, output_1) = f.new_output(1000, 0);
    f.run();
    check_output_position_event(&output_obj_1, (0, 0));

    let (output_obj_2, _) = f.new_output(0, 1000);
    f.run();
    f.run();
    check_output_position_event(&output_obj_1, (1000, 0));
    check_output_position_event(&output_obj_2, (0, 1000));

    f.testwl.move_output(&output_1, 1000, 2000);
    f.run();
    f.run();
    check_output_position_event(&output_obj_1, (1000, 1000));
    check_output_position_event(&output_obj_2, (0, 0));

    // Global output offset does not change
    f.testwl.move_output(&output_1, 1000, 1000);
    f.run();
    f.run();
    check_output_position_event(&output_obj_1, (1000, 0));
    assert!(&output_obj_2.data.events.lock().unwrap().is_empty());
}

#[test]
fn output_offset_multi_output_xdg() {
    let (mut f, _) = TestFixture::new_with_compositor();
    let man = f.enable_xdg_output();

    let (output_obj_1, output_1) = f.new_output(0, 0);
    let output_xdg_1 = f.create_xdg_output(&man, output_obj_1.obj.clone());
    f.run();
    std::mem::take(&mut *output_obj_1.data.events.lock().unwrap());
    f.testwl.move_xdg_output(&output_1, 1000, 0);
    f.run();
    f.run();
    check_output_position_event_xdg(&output_xdg_1, &output_obj_1, (0, 0), true);

    let (output_obj_2, output_2) = f.new_output(1000, 1000);
    let output_xdg_2 = f.create_xdg_output(&man, output_obj_2.obj.clone());
    f.run();
    std::mem::take(&mut *output_obj_2.data.events.lock().unwrap());
    f.testwl.move_xdg_output(&output_2, 0, 1000);
    f.run();
    f.run();
    check_output_position_event_xdg(&output_xdg_1, &output_obj_1, (1000, 0), true);
    check_output_position_event_xdg(&output_xdg_2, &output_obj_2, (0, 1000), true);

    f.testwl.move_xdg_output(&output_1, 1000, 2000);
    f.run();
    f.run();
    check_output_position_event_xdg(&output_xdg_1, &output_obj_1, (1000, 1000), true);
    check_output_position_event_xdg(&output_xdg_2, &output_obj_2, (0, 0), true);

    f.testwl.move_xdg_output(&output_1, 1000, 1000);
    f.run();
    f.run();
    check_output_position_event_xdg(&output_xdg_1, &output_obj_1, (1000, 0), false);
    assert!(output_xdg_2.data.events.lock().unwrap().is_empty());
    assert!(output_obj_2.data.events.lock().unwrap().is_empty());
}

#[test]
fn output_offset_remove_output() {
    let (mut f, _) = TestFixture::new_with_compositor();

    let (output_ext_c, output_ext) = f.new_output(0, 0);
    let (output_main_c, _) = f.new_output(1000, 500);
    f.run();
    f.run();

    check_output_position_event(&output_ext_c, (0, 0));
    check_output_position_event(&output_main_c, (1000, 500));

    f.remove_output(output_ext);
    f.run();
    f.run();
    check_output_position_event(&output_main_c, (0, 0));
}

#[test]
fn remove_all_outputs() {
    let (mut f, _) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    f.run();

    f.remove_output(output);
    f.run();
}

#[test]
fn late_output_scale_after_remove_output() {
    let (mut f, _) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    f.run();

    f.remove_output(output.clone());
    output.scale(2);
    output.done();
    f.run();
}

#[test]
fn output_offset_surface_positioning() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    f.new_output(0, 0);
    let (_, output) = f.new_output(500, 100);
    f.run();

    let window = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();

    let mut toplevel_pos = WindowDims {
        x: 500,
        y: 100,
        width: 100,
        height: 100,
    };
    f.assert_window_dimensions(window, toplevel_id, toplevel_pos);

    let popup = Window::new(2);
    let (_, p_id) = f.create_popup(
        &comp,
        PopupBuilder::new(popup, window, toplevel_id).x(510).y(110),
    );
    let mut popup_dims = WindowDims {
        x: 510,
        y: 110,
        width: 50,
        height: 50,
    };
    f.testwl.move_surface_to_output(p_id, &output);
    f.run();
    let data = f.testwl.get_surface_data(p_id).unwrap();
    assert_eq!(
        data.popup().positioner_state.offset,
        testwl::Vec2 { x: 10, y: 10 }
    );
    f.assert_window_dimensions(popup, p_id, popup_dims);

    f.testwl.move_output(&output, 600, 200);
    f.run();
    f.run();

    toplevel_pos.x = 600;
    toplevel_pos.y = 200;
    f.assert_window_dimensions(window, toplevel_id, toplevel_pos);
    let data = f.testwl.get_surface_data(p_id).unwrap();
    assert_eq!(
        data.popup().positioner_state.offset,
        testwl::Vec2 { x: 10, y: 10 }
    );
    popup_dims.x = 610;
    popup_dims.y = 210;
    f.assert_window_dimensions(popup, p_id, popup_dims);

    f.testwl.move_output(&output, -100, -200);
    f.run();
    f.run();

    toplevel_pos.x = 0;
    toplevel_pos.y = 0;
    f.assert_window_dimensions(window, toplevel_id, toplevel_pos);
    let data = f.testwl.get_surface_data(p_id).unwrap();
    assert_eq!(
        data.popup().positioner_state.offset,
        testwl::Vec2 { x: 10, y: 10 }
    );
    popup_dims.x = 10;
    popup_dims.y = 10;
    f.assert_window_dimensions(popup, p_id, popup_dims);
}

#[test]
fn popup_follows_parent_until_its_own_output_enter() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, first) = f.new_output(0, 0);
    let (_, second) = f.new_output(500, 100);
    f.run();
    let parent = Window::new(1);
    let (_, parent_id) = f.create_toplevel(&comp, parent);
    f.testwl.move_surface_to_output(parent_id, &second);
    f.run();

    let popup = Window::new(2);
    let (_, popup_id) = f.create_popup(
        &comp,
        PopupBuilder::new(popup, parent, parent_id).x(510).y(110),
    );
    // No enter for the popup yet: the X11 offset must follow its real xdg parent.
    f.testwl.move_output(&second, 600, 200);
    f.run();
    f.run();
    let dims = f.connection().window(popup).dims;
    assert_eq!((dims.x, dims.y), (610, 210));

    // An explicit output association takes precedence over the parent's.
    f.testwl.move_surface_to_output(popup_id, &first);
    f.run();
    f.testwl.move_output(&second, 700, 300);
    f.run();
    f.run();
    let dims = f.connection().window(popup).dims;
    assert_eq!((dims.x, dims.y), (10, 10));
}

#[test]
fn output_offset_xdg_override() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.new_output(0, 0);
    f.run();

    let (output_obj, output) = f.new_output(500, 100);
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(id, &output);
    f.run();

    let test_position = |f: &TestFixture<_>, x, y| {
        let data = &f.connection().windows[&window];
        assert_eq!(data.dims.x, x);
        assert_eq!(data.dims.y, y);
    };
    test_position(&f, 500, 100);

    let man = f.enable_xdg_output();
    f.create_xdg_output(&man, output_obj.obj.clone());
    f.testwl.move_xdg_output(&output, 0, 0);
    f.run();
    test_position(&f, 0, 0);

    f.testwl.move_xdg_output(&output, 1000, 22);
    f.run();
    test_position(&f, 1000, 22);

    f.testwl.move_output(&output, 600, 200);
    f.run();
    f.run();
    test_position(&f, 1000, 22);
}

#[test]
fn output_offset_negative_position() {
    let mut f = TestFixture::new();
    std::mem::take(&mut *f.registry.data.events.lock().unwrap());
    let (output, _) = f.new_output(-500, -500);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 0));

    let (output2, _) = f.new_output(0, 0);
    f.run();
    f.run();
    check_output_position_event(&output2, (500, 500));
    assert!(output.data.events.lock().unwrap().is_empty());

    let (output3, _) = f.new_output(500, 500);
    f.run();
    f.run();
    check_output_position_event(&output3, (1000, 1000));
    assert!(output.data.events.lock().unwrap().is_empty());
    assert!(output2.data.events.lock().unwrap().is_empty());
}

#[test]
fn output_offset_negative_position_update() {
    let mut f = TestFixture::new();
    std::mem::take(&mut *f.registry.data.events.lock().unwrap());

    let (output, _) = f.new_output(-500, -500);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 0));

    let (output2, _) = f.new_output(0, -1000);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 500));
    check_output_position_event(&output2, (500, 0));

    let (output3, o3) = f.new_output(-1000, 0);
    f.run();
    f.run();
    check_output_position_event(&output, (500, 500));
    check_output_position_event(&output2, (1000, 0));
    check_output_position_event(&output3, (0, 1000));

    f.testwl.move_output(&o3, 0, 0);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 500));
    check_output_position_event(&output2, (500, 0));
    check_output_position_event(&output3, (500, 1000));
}

#[test]
fn output_offset_negative_position_update_xdg() {
    let mut f = TestFixture::new();
    std::mem::take(&mut *f.registry.data.events.lock().unwrap());
    let xdg = f.enable_xdg_output();

    let (output, _) = f.new_output(-500, -500);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 0));

    let (output2, output_s) = f.new_output(0, 0);
    let xdg_output = f.create_xdg_output(&xdg, output2.obj.clone());
    f.run();
    std::mem::take(&mut *output2.data.events.lock().unwrap());
    f.testwl.move_xdg_output(&output_s, 0, -1000);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 500));
    check_output_position_event_xdg(&xdg_output, &output2, (500, 0), true);
}

#[test]
fn popup_slide_preserves_unslid_pixels() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();
    let parent = Window::new(1);
    let (_, parent_id) = f.create_toplevel(&comp, parent);
    f.testwl.move_surface_to_output(parent_id, &output);
    f.run();

    let popup = Window::new(2);
    let dims = WindowDims {
        x: 180,
        y: 51,
        width: 61,
        height: 49,
    };
    let (buffer, surface) = comp.create_surface();
    f.new_window(
        popup,
        true,
        WindowData {
            mapped: true,
            dims,
            ..Default::default()
        },
    );
    f.map_window(&comp, popup, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    let requested = f
        .testwl
        .get_surface_data(id)
        .unwrap()
        .popup()
        .positioner_state
        .offset;
    assert_eq!(requested, testwl::Vec2 { x: 90, y: 26 });
    f.testwl.configure_popup_at(
        id,
        testwl::Vec2 {
            x: 69,
            y: requested.y,
        },
    );
    f.run();
    assert_eq!(
        f.connection().window(popup).dims,
        WindowDims { x: 138, ..dims }
    );
}

#[test]
fn reconfigure_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, t_id) = f.create_toplevel(&comp, toplevel);

    let popup = Window::new(2);
    let (_, p_id) = f.create_popup(&comp, PopupBuilder::new(popup, toplevel, t_id).x(20).y(40));

    let new_dims = WindowDims {
        x: 40,
        y: 60,
        width: 80,
        height: 100,
    };
    f.reconfigure_window(popup, new_dims, true);
    f.run();
    f.run();
    f.assert_window_dimensions(popup, p_id, new_dims);
}

#[test]
fn reconfigure_popup_after_map() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    f.create_toplevel(&comp, toplevel);

    let popup = Window::new(2);
    let old_dims = WindowDims {
        x: 20,
        y: 40,
        width: 10,
        height: 10,
    };
    let new_dims = WindowDims {
        x: 40,
        y: 60,
        width: 80,
        height: 100,
    };

    let (buffer, surface) = comp.create_surface();
    let popup_data = WindowData {
        mapped: true,
        dims: old_dims,
        fullscreen: false,
    };
    f.new_window(popup, true, popup_data);
    f.satellite.map_window(popup);
    f.reconfigure_window(popup, new_dims, true);
    f.associate_window(&comp, popup, &surface);
    f.run();
    surface
        .send_request(Req::<WlSurface>::Attach {
            buffer: Some(buffer.obj.clone()),
            x: 0,
            y: 0,
        })
        .unwrap();
    f.run();
    let p_id = f.check_new_surface();
    f.testwl.configure_popup(p_id);
    f.run();
    f.assert_window_dimensions(popup, p_id, new_dims);
}

#[test]
fn drag_around_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, t_id) = f.create_toplevel(&comp, toplevel);

    let popup = Window::new(2);
    let (_, p_id) = f.create_popup(&comp, PopupBuilder::new(popup, toplevel, t_id).x(0).y(0));

    let before_counter = f.connection().set_window_dims_counter;
    let mut new_dims = WindowDims {
        x: 0,
        y: 0,
        width: 10,
        height: 10,
    };
    for _ in 0..10 {
        new_dims.x += 5;
        new_dims.y += 5;
        f.reconfigure_window(popup, new_dims, true);
    }
    f.run();
    f.run();
    f.assert_window_dimensions(popup, p_id, new_dims);

    let after_counter = f.connection().set_window_dims_counter;
    assert_eq!(before_counter + 1, after_counter);
}

#[test]
fn reconfigure_toplevel() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, surface) = f.create_toplevel(&comp, toplevel);

    let mut dims = WindowDims {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };
    f.assert_window_dimensions(toplevel, surface, dims);

    dims.width = 80;
    dims.height = 120;
    let final_dims = dims;
    // A toplevel can be resized, but not change position
    dims.x = 20;
    dims.y = 20;
    f.reconfigure_window(toplevel, dims, false);
    f.run();
    f.run();

    f.assert_window_dimensions(toplevel, surface, final_dims);
}

type EventMatcher<'a, Event> = Box<dyn FnMut(&Event) -> bool + 'a>;
#[track_caller]
fn events_check<Event: std::fmt::Debug, const N: usize>(
    mut it: impl Iterator<Item = Event>,
    mut matchers: [EventMatcher<'_, Event>; N],
) {
    for (idx, matcher) in matchers.iter_mut().enumerate() {
        let item = it.next();
        if item.is_none() {
            panic!("event {idx} does not exist");
        }
        if !matcher(item.as_ref().unwrap()) {
            panic!("event {idx} was wrong ({item:?})");
        }
    }

    let mut remaining = it.peekable();
    if remaining.peek().is_some() {
        panic!("remaining events: {:?}", remaining.collect::<Vec<_>>());
    }
}

#[test]
fn tablet_smoke_test() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let seat = TestObject::<ZwpTabletSeatV2>::from_request(
        &comp.tablet_man.obj,
        zwp_tablet_manager_v2::Request::GetTabletSeat {
            seat: comp.seat.obj,
        },
    );
    // Not sure why exactly this requires 4 runs but it works so idk
    for _ in 0..4 {
        f.run();
    }

    let events = std::mem::take(&mut *seat.data.events.lock().unwrap()).into_iter();
    let (mut tab_id, mut tool_id, mut pad_id) = (None, None, None);
    events_check(
        events,
        [
            Box::new(|e| match e {
                zwp_tablet_seat_v2::Event::TabletAdded { id } => {
                    tab_id = Some(id.clone());
                    true
                }
                _ => false,
            }),
            Box::new(|e| match e {
                zwp_tablet_seat_v2::Event::ToolAdded { id } => {
                    tool_id = Some(id.clone());
                    true
                }
                _ => false,
            }),
            Box::new(|e| match e {
                zwp_tablet_seat_v2::Event::PadAdded { id } => {
                    pad_id = Some(id.clone());
                    true
                }
                _ => false,
            }),
        ],
    );
    let (tab_id, tool_id, pad_id) = (tab_id.unwrap(), tool_id.unwrap(), pad_id.unwrap());

    // For reasons beyond my mortal understanding, `id.object_data()` does not work properly.
    let tab_data = f.object_data(&tab_id);
    let tab_events = std::mem::take(&mut *tab_data.events.lock().unwrap()).into_iter();
    events_check(
        tab_events,
        [
            Box::new(|e| matches!(e, zwp_tablet_v2::Event::Name { name } if name == "tabby")),
            Box::new(|e| matches!(e, zwp_tablet_v2::Event::Done)),
        ],
    );

    let tool_data = f.object_data(&tool_id);
    let tool_events = std::mem::take(&mut *tool_data.events.lock().unwrap()).into_iter();
    events_check(
        tool_events,
        [
            Box::new(|e| {
                matches!(
                    e,
                    zwp_tablet_tool_v2::Event::Type {
                        tool_type: WEnum::Value(zwp_tablet_tool_v2::Type::Finger)
                    }
                )
            }),
            Box::new(|e| matches!(e, zwp_tablet_tool_v2::Event::Done)),
        ],
    );

    let pad_data = f.object_data(&pad_id);
    let pad_events = std::mem::take(&mut *pad_data.events.lock().unwrap()).into_iter();
    let mut group = None;
    events_check(
        pad_events,
        [
            Box::new(|e| matches!(e, zwp_tablet_pad_v2::Event::Buttons { buttons: 5 })),
            Box::new(|e| match e {
                zwp_tablet_pad_v2::Event::Group { pad_group } => {
                    group = Some(pad_group.clone());
                    true
                }
                _ => false,
            }),
            Box::new(|e| matches!(e, zwp_tablet_pad_v2::Event::Done)),
        ],
    );

    let group = group.unwrap();
    let g_data = f.object_data(&group);
    let g_events = std::mem::take(&mut *g_data.events.lock().unwrap()).into_iter();
    events_check(
        g_events,
        [
            Box::new(|e| {
                matches!(e,
                zwp_tablet_pad_group_v2::Event::Buttons { buttons } if buttons.is_empty())
            }),
            Box::new(|e| matches!(e, zwp_tablet_pad_group_v2::Event::Ring { .. })),
            Box::new(|e| matches!(e, zwp_tablet_pad_group_v2::Event::Strip { .. })),
            Box::new(|e| matches!(e, zwp_tablet_pad_group_v2::Event::Done)),
        ],
    )
}

#[test]
fn fullscreen_heuristic() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, output) = f.new_output(0, 0);

    let window1 = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window1);
    f.testwl.move_surface_to_output(id, &output);
    f.run();

    let mut check_fullscreen = |id, override_redirect| {
        let window = Window::new(id);
        let (buffer, surface) = comp.create_surface();
        let data = WindowData {
            mapped: true,
            dims: WindowDims {
                x: 0,
                y: 0,
                // Outputs default to 1000x1000 in testwl
                width: 1000,
                height: 1000,
            },
            fullscreen: false,
        };
        f.new_window(window, override_redirect, data);
        f.map_window(&comp, window, &surface.obj, &buffer);
        f.run();
        let id = f.check_new_surface();
        let surface_data = f.testwl.get_surface_data(id).unwrap();
        assert!(
            surface_data.surface
                == f.testwl
                    .get_object::<s_proto::wl_surface::WlSurface>(id)
                    .unwrap()
        );

        let Some(testwl::SurfaceRole::Toplevel(toplevel_data)) = &surface_data.role else {
            panic!("Expected toplevel, got {:?}", surface_data.role);
        };

        assert!(
            toplevel_data
                .states
                .contains(&xdg_toplevel::State::Fullscreen),
            "states: {:?}",
            toplevel_data.states
        );
    };

    check_fullscreen(2, false);
    check_fullscreen(3, true);
}

#[test]
fn scaled_output_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    let scale = 2;
    output.scale(scale);
    output.done();
    f.run();
    f.run();

    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();

    let popup = Window::new(2);
    let builder = PopupBuilder::new(popup, toplevel, toplevel_id)
        .x(50)
        .y(50)
        .scale(scale);
    let initial_dims = builder.dims;
    let (_, popup_id) = f.create_popup(&comp, builder);
    f.testwl.move_surface_to_output(popup_id, &output);
    f.run();
    assert_eq!(
        initial_dims,
        f.connection().window(popup).dims,
        "X11 dimensions changed after configure"
    );
}

#[test]
fn fractional_scale_popup() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);

    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    let surface_data = f
        .testwl
        .get_surface_data(toplevel_id)
        .expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");

    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();
    f.run();

    let popup = Window::new(2);
    let builder = PopupBuilder::new(popup, toplevel, toplevel_id)
        .x(60)
        .y(60)
        .width(61)
        .height(61)
        .scale(1.5);
    let initial_dims = builder.dims;
    f.create_popup(&comp, builder);
    f.run();
    assert_eq!(
        initial_dims,
        f.connection().window(popup).dims,
        "X11 dimensions changed after configure"
    );
}

#[test]
fn scaled_output_small_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();

    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();

    let popup = Window::new(2);
    let builder = PopupBuilder::new(popup, toplevel, toplevel_id)
        .x(50)
        .y(50)
        .width(1)
        .height(1)
        .check_size_and_pos(false);

    let (_, popup_id) = f.create_popup(&comp, builder);
    f.testwl.move_surface_to_output(popup_id, &output);
    // Dimensions are asserted positive in set_window_dims
    f.run();
}

#[test]
fn fractional_scale_small_popup() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();

    let (_, output) = f.new_output(0, 0);
    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    let data = f.testwl.get_surface_data(toplevel_id).unwrap();
    let fractional = data
        .fractional
        .as_ref()
        .expect("Missing fracitonal scale data");
    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();
    f.run();

    {
        let data = f.testwl.get_surface_data(toplevel_id).unwrap();
        let viewport = data.viewport.as_ref().expect("Missing viewport");
        assert_eq!(viewport.width, 67);
        assert_eq!(viewport.height, 67);
    }

    f.reconfigure_window(
        toplevel,
        WindowDims {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        false,
    );
    f.run();

    let popup = Window::new(2);
    let builder = PopupBuilder::new(popup, toplevel, toplevel_id)
        .width(1)
        .height(1)
        .check_size_and_pos(false);

    let (_, popup_id) = f.create_popup(&comp, builder);

    let data = f
        .testwl
        .get_surface_data(popup_id)
        .expect("Missing popup data");
    let pos = &data.popup().positioner_state;
    assert_eq!(pos.size.unwrap(), testwl::Vec2 { x: 1, y: 1 });
    assert_eq!(
        pos.anchor_rect.as_ref().unwrap().size,
        testwl::Vec2 { x: 1, y: 1 }
    );

    let dims = WindowDims {
        x: 0,
        y: 0,
        width: 2,
        height: 1,
    };
    f.reconfigure_window(popup, dims, true);
    f.run();

    let dims = f.connection().window(popup).dims;
    assert!(dims.width > 0);
    assert!(dims.height > 0);

    let data = f
        .testwl
        .get_surface_data(popup_id)
        .expect("Missing popup data");
    let pos = &data.popup().positioner_state;
    assert_eq!(pos.size.unwrap(), testwl::Vec2 { x: 1, y: 1 });
}

#[test]
fn reconfigure_dimensions_never_zero() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();

    let (_, output) = f.new_output(0, 0);
    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    let data = f.testwl.get_surface_data(toplevel_id).unwrap();
    let fractional = data
        .fractional
        .as_ref()
        .expect("Missing fracitonal scale data");
    fractional.preferred_scale(30); // 0.25 scale

    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();
    f.run();

    f.testwl.configure_toplevel(toplevel_id, 1, 1, vec![]);
    // Dimensions are asserted positive in set_window_dims
    f.run();
}

#[test]
fn toplevel_size_limits_scaled() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();

    let window = Window::new(1);
    let (buffer, surface) = comp.create_surface();
    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            width: 50,
            height: 50,
            ..Default::default()
        },
        fullscreen: false,
    };
    f.new_window(window, false, data);
    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: Some(WinSize {
                width: 20,
                height: 20,
            }),
            max_size: Some(WinSize {
                width: 100,
                height: 100,
            }),
        },
    );

    f.map_window(&comp, window, &surface.obj, &buffer);
    f.run();

    let id = f.check_new_surface();

    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(toplevel.min_size, Some(testwl::Vec2 { x: 10, y: 10 }));
    assert_eq!(toplevel.max_size, Some(testwl::Vec2 { x: 50, y: 50 }));

    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: Some(WinSize {
                width: 40,
                height: 40,
            }),
            max_size: Some(WinSize {
                width: 200,
                height: 200,
            }),
        },
    );
    f.run();
    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(toplevel.min_size, Some(testwl::Vec2 { x: 20, y: 20 }));
    assert_eq!(toplevel.max_size, Some(testwl::Vec2 { x: 100, y: 100 }));

    // test sizing with decorations
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 100, 100, vec![]);
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(
        toplevel.min_size,
        Some(testwl::Vec2 {
            x: 20,
            y: 20 + bar_h
        })
    );
    assert_eq!(
        toplevel.max_size,
        Some(testwl::Vec2 {
            x: 100,
            y: 100 + bar_h
        })
    );

    // Try unsetting size hints one after another
    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: Some(WinSize {
                width: 40,
                height: 40,
            }),
            max_size: None,
        },
    );
    f.run();
    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(
        toplevel.min_size,
        Some(testwl::Vec2 {
            x: 20,
            y: 20 + bar_h
        })
    );
    assert_eq!(toplevel.max_size, None);

    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: None,
            max_size: None,
        },
    );
    f.run();
    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(toplevel.min_size, None);
    assert_eq!(toplevel.max_size, None);
}

#[test]
fn subpopup_positioning() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let win_toplevel = Window::new(1);
    let (_, id_toplevel) = f.create_toplevel(&comp, win_toplevel);

    f.testwl.move_pointer_to(id_toplevel, 0.0, 0.0);
    f.run();

    let win_popup = Window::new(2);
    let (_, id_popup) = f.create_popup(
        &comp,
        PopupBuilder::new(win_popup, win_toplevel, id_toplevel)
            .x(25)
            .y(25),
    );

    f.testwl.move_pointer_to(id_popup, 1.0, 1.0);
    f.run();

    let win_subpopup = Window::new(3);

    f.create_popup(
        &comp,
        PopupBuilder::new(win_subpopup, win_toplevel, id_toplevel)
            .x(50)
            .y(50),
    );

    let dims = f.connection().window(win_subpopup).dims;
    assert_eq!(dims.x, 50);
    assert_eq!(dims.y, 50);
}

#[test]
fn transient_for_toplevel() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);

    let sub_toplevel = Window::new(2);
    let (buffer, surface) = comp.create_surface();
    f.new_window(
        sub_toplevel,
        false,
        WindowData {
            mapped: true,
            dims: WindowDims {
                width: 50,
                height: 50,
                ..Default::default()
            },
            fullscreen: false,
        },
    );

    f.satellite.set_transient_for(sub_toplevel, toplevel);
    f.map_window(&comp, sub_toplevel, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    let toplevel_data = f.testwl.get_surface_data(toplevel_id).unwrap();
    let sub_data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(
        sub_data.toplevel().parent,
        Some(toplevel_data.toplevel().toplevel.clone())
    );
}

#[test]
fn touch_fractional_scale() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let touch = TestObject::<WlTouch>::from_request(&comp.seat.obj, wl_seat::Request::GetTouch {});
    f.run();

    let toplevel = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, toplevel);
    f.testwl.move_surface_to_output(id, &output);

    let data = f.testwl.get_surface_data(id).unwrap();
    let server_surface = data.surface.clone();
    let fractional = data.fractional.as_ref().cloned().unwrap();

    let do_touch = |f: &mut TestFixture<_>, x, y| {
        f.testwl.touch().down(0, 0, &server_surface, 0, x, y);
        f.testwl.dispatch();
        f.run();
        f.run();
        let events = &mut touch.data.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let event = events.pop().unwrap();
        let wl_touch::Event::Down { x, y, .. } = event else {
            panic!("Got unexpected event: {event:?}");
        };
        (x, y)
    };

    let (x, y) = do_touch(&mut f, 20.0, 40.0);
    assert_eq!(x, 20.0);
    assert_eq!(y, 40.0);

    fractional.preferred_scale(180); // 1.5 scale
    f.run();
    let (x, y) = do_touch(&mut f, 20.0, 40.0);
    assert_eq!(x, 20.0 * 1.5);
    assert_eq!(y, 40.0 * 1.5);
}

#[test]
fn tablet_tool_fractional_scale() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let toplevel = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, toplevel);
    let surface_data = f.testwl.get_surface_data(id).unwrap();
    let fractional = surface_data.fractional.as_ref().cloned().unwrap();
    let server_surface = surface_data.surface.clone();
    f.testwl.move_surface_to_output(id, &output);

    let seat = TestObject::<ZwpTabletSeatV2>::from_request(
        &comp.tablet_man.obj,
        zwp_tablet_manager_v2::Request::GetTabletSeat {
            seat: comp.seat.obj,
        },
    );
    // Not sure why exactly this requires 4 runs but it works so idk
    for _ in 0..4 {
        f.run();
    }

    let mut tool = None;
    for event in seat.data.events.lock().unwrap().drain(..) {
        if let zwp_tablet_seat_v2::Event::ToolAdded { id } = event {
            tool = Some(id.clone());
            break;
        }
    }

    let client_tool = tool.expect("Didn't get tool");
    let client_data = f.object_data(&client_tool);
    let server_tool = f.testwl.tablet_tool().clone();
    let tablet = f.testwl.tablet().clone();

    let get_motion = || {
        let events = &mut *client_data.events.lock().unwrap();
        let event = events.pop();
        let Some(zwp_tablet_tool_v2::Event::Motion { x, y }) = event else {
            panic!("Didn't get motion event: {event:?}");
        };
        (x, y)
    };

    server_tool.proximity_in(0, &tablet, &server_surface);
    server_tool.motion(20.0, 40.0);
    f.testwl.dispatch();
    f.run();
    f.run();

    let (x, y) = get_motion();
    assert_eq!(x, 20.0);
    assert_eq!(y, 40.0);

    fractional.preferred_scale(180); // 1.5 scale
    server_tool.proximity_in(0, &tablet, &server_surface);
    server_tool.motion(20.0, 40.0);
    f.testwl.dispatch();
    f.run();
    f.run();

    let (x, y) = get_motion();
    assert_eq!(x, 20.0 * 1.5);
    assert_eq!(y, 40.0 * 1.5);
}

#[test]
fn output_updated_before_x_connection() {
    let mut f = EarlyTestFixture::new_early_with_options(SetupOptions::default());
    let comp = f.compositor();
    let (_, output) = f.new_output(-20, -20);

    let mut f = f.upgrade_connection(FakeXConnection::default());

    let window = Window::new(1);
    let (_, surface_id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(surface_id, &output);
    f.run();
    f.run();
    let data = &f.connection().windows[&window];
    assert_eq!(data.dims.x, 0);
    assert_eq!(data.dims.y, 0);
}

#[test]
fn quick_empty_data_offer() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlKeyboard>::from_request(&comp.seat.obj, wl_seat::Request::GetKeyboard {});
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);
    f.testwl.create_data_offer(vec![testwl::PasteData {
        mime_type: "text".to_string(),
        data: b"abc".to_vec(),
    }]);
    f.testwl.empty_data_offer();
    f.run();

    let selection = f.satellite.new_selection::<Clipboard>();
    assert!(selection.is_none());
}

#[test]
fn quick_destroy_window_with_serial() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let window = Window::new(1);
    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            x: 0,
            y: 0,
            width: 50,
            height: 50,
        },
        fullscreen: false,
    };
    f.new_window(window, false, data);
    f.satellite.map_window(window);

    let (_, surface) = comp.create_surface();
    let xwl = TestObject::<XwaylandSurfaceV1>::from_request(
        &comp.shell.obj,
        Req::<XwaylandShellV1>::GetXwaylandSurface {
            surface: surface.clone(),
        },
    );

    let serial = f.surface_serial;
    let serial_lo = (serial & 0xFF) as u32;
    let serial_hi = ((serial >> 8) & 0xFF) as u32;
    xwl.send_request(Req::<XwaylandSurfaceV1>::SetSerial {
        serial_lo,
        serial_hi,
    })
    .unwrap();
    f.satellite
        .set_window_serial(window, [serial_lo, serial_hi]);
    f.satellite.unmap_window(window);
    f.satellite.destroy_window(window);
    f.run();

    let id = f.testwl.last_created_surface_id().unwrap();
    let surface_data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        surface_data.role.is_none(),
        "Surface unexpectedly has role: {:?}",
        surface_data.role
    );
}

#[test]
fn scaled_pointer_lock_position_hint() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});

    let (_, output) = f.new_output(0, 0);
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);
    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(id, &output);
    f.run();
    f.run();

    let locked_pointer = TestObject::<ZwpLockedPointerV1>::from_request(
        &comp.pointer_constraints.obj,
        zwp_pointer_constraints_v1::Request::LockPointer {
            surface: surface.obj.clone(),
            pointer: pointer.obj.clone(),
            region: None,
            lifetime: WEnum::Value(zwp_pointer_constraints_v1::Lifetime::Persistent),
        },
    );
    locked_pointer.set_cursor_position_hint(75.0, 75.0);
    f.run();
    f.run();

    let lock_data = f
        .testwl
        .locked_pointer()
        .expect("Missing locked pointer data");
    assert_eq!(lock_data.surface, id);
    assert_eq!(
        lock_data.cursor_hint,
        Some(testwl::Vec2f { x: 50.0, y: 50.0 })
    );
}

#[test]
fn fractional_preference_without_xdg_output() {
    for before_enter in [false, true] {
        let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
        f.satellite.compositor_scaling = true;
        let comp = f.compositor();
        let (_, output) = f.new_output(0, 0);
        output.scale(2);
        output.done();
        let (_, id) = f.create_toplevel(&comp, Window::new(1));
        let fractional = f
            .testwl
            .get_surface_data(id)
            .unwrap()
            .fractional
            .clone()
            .unwrap();
        if before_enter {
            fractional.preferred_scale(180);
        }
        f.testwl.move_surface_to_output(id, &output);
        if !before_enter {
            fractional.preferred_scale(180);
        }
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 1.5);

        output.scale(2);
        output.done();
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 1.5);

        output.scale(1);
        output.done();
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 1.0);
    }
}

#[test]
fn ambiguous_fractional_preferences_do_not_replace_monitor_scales() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    f.satellite.compositor_scaling = true;
    let comp = f.compositor();
    let (_, left) = f.new_output(0, 0);
    let (_, right) = f.new_output(1000, 0);
    for output in [&left, &right] {
        output.scale(2);
        output.done();
    }
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    let data = f.testwl.get_surface_data(id).unwrap();
    let fractional = data.fractional.clone().unwrap();
    let surface = data.surface.clone();
    f.testwl.move_surface_to_output(id, &left);
    fractional.preferred_scale(150);
    surface.leave(&left);
    f.testwl.move_surface_to_output(id, &right);
    fractional.preferred_scale(150);
    f.testwl.dispatch();
    f.run();
    // Both integer scales are 2. A preference during the transition cannot
    // tell us which of the monitors would be safe to downscale.
    assert_eq!(f.satellite.global_scale, 2.0);
    left.scale(1);
    left.done();
    fractional.preferred_scale(180);
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
    fractional.preferred_scale(120);
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
}

#[test]
fn narrow_logical_output_uses_the_more_precise_axis() {
    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let manager = f.enable_xdg_output();
    let (wl, host) = f.new_output(0, 0);
    let _xdg = f.create_xdg_output(&manager, wl.obj.clone());
    let xdg = f.testwl.get_xdg_output(&host).unwrap();
    host.mode(s_proto::wl_output::Mode::Current, 320, 1920, 60_000);
    xdg.logical_size(116, 698);
    host.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.75);
    // A later integer wl_output.scale must not overwrite exact geometry.
    host.scale(3);
    host.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.75);
}

#[test]
fn legacy_output_fallback_retains_the_surviving_scale() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, low) = f.new_output(0, 0);
    let (_, high) = f.new_output(1000, 0);
    high.scale(2);
    high.done();
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &low);
    f.testwl.move_surface_to_output(id, &high);
    f.run();
    assert_eq!(f.connection().window(Window::new(1)).dims.x, 1000);
    f.remove_output(high);
    assert_eq!(f.satellite.global_scale, 1.0);
    assert_eq!(f.connection().window(Window::new(1)).dims.x, 0);
    low.scale(3);
    low.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 3.0);
}

#[test]
fn wide_output_offsets_saturate_at_the_wire_format() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, _left) = f.new_output(i32::MIN, 0);
    let (_, right) = f.new_output(i32::MAX, 0);
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &right);
    f.run();
    assert_eq!(f.connection().window(Window::new(1)).dims.x, i16::MAX);
}

#[test]
fn compositor_scale_survives_output_fallback() {
    for (fractional, explicit_leave) in [(false, false), (false, true), (true, false)] {
        let mut f = TestFixture::new_pre_connect(|testwl| {
            if fractional {
                testwl.enable_fractional_scale();
            }
        });
        f.satellite.compositor_scaling = true;
        let comp = f.compositor();
        let (_, low) = f.new_output(0, 0);
        let (_, high) = f.new_output(1000, 0);
        high.scale(2);
        high.done();
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0);

        let (_, id) = f.create_toplevel(&comp, Window::new(1));
        f.testwl.move_surface_to_output(id, &low);
        f.testwl.move_surface_to_output(id, &high);
        f.run();
        assert_eq!(f.connection().window(Window::new(1)).dims.x, 2000);
        if explicit_leave {
            f.testwl.get_surface_data(id).unwrap().surface.leave(&high);
            f.testwl.dispatch();
            f.run();
        }
        f.remove_output(high);
        assert_eq!(f.satellite.global_scale, 1.0);
        assert_eq!(f.connection().window(Window::new(1)).dims.x, 0);
        low.scale(2);
        low.done();
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0);
    }
}

#[test]
fn compositor_viewport_keeps_logical_size() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    f.satellite.base_scale_override = Some(1.25);
    let (_, _output) = f.new_output(0, 0);
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);
    f.testwl
        .configure_toplevel(id, 1363, 767, vec![xdg_toplevel::State::Maximized]);
    f.run();
    let dims = f.connection().window(window).dims;
    assert_eq!((dims.width, dims.height), (1704, 959));
    let data = f.testwl.get_surface_data(id).unwrap();
    let viewport = data.viewport.as_ref().unwrap();
    assert_eq!((viewport.width, viewport.height), (1363, 767));
}

#[test]
fn constrained_viewport_survives_unrelated_hotplug() {
    for state in [
        xdg_toplevel::State::Maximized,
        xdg_toplevel::State::Fullscreen,
    ] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = true;
        let (_, low) = f.new_output(0, 0);
        let window = Window::new(1);
        let (_, id) = f.create_toplevel(&comp, window);
        f.testwl.move_surface_to_output(id, &low);
        f.testwl.configure_toplevel(id, 800, 600, vec![state]);
        f.run();

        let (_, high) = f.new_output(1000, 0);
        high.scale(2);
        high.done();
        f.testwl.dispatch();
        f.run();
        let dims = f.connection().window(window).dims;
        assert_eq!((dims.width, dims.height), (1600, 1200));
        let data = f.testwl.get_surface_data(id).unwrap();
        let viewport = data.viewport.as_ref().unwrap();
        assert_eq!((viewport.width, viewport.height), (800, 600));

        f.remove_output(high);
        check_window_and_viewport_size(&f, window, id, 800, 600);

        // A regular configure must clear the last constrained size.
        f.testwl.configure_toplevel(id, 500, 300, vec![]);
        f.run();
        low.scale(2);
        low.done();
        f.testwl.dispatch();
        f.run();
        let dims = f.connection().window(window).dims;
        assert_eq!((dims.width, dims.height), (500, 300));
    }
}

#[test]
fn viewport_preserves_positive_dimensions() {
    use super::event::{configured_dimension, viewport_dimension};

    for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 3.0, 8.0] {
        assert_eq!(viewport_dimension(1, scale), 1);
        for logical in 1..=4096 {
            let physical = configured_dimension(logical, scale);
            assert_eq!(viewport_dimension(physical, scale), logical);
        }
    }
    assert_eq!(configured_dimension(i32::MAX, 8.0), u16::MAX);
}

#[test]
fn ignore_preferred_scale_after_the_last_output_disappears() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let (_, output_main) = f.new_output(0, 0);
    let (_, output_ext) = f.new_output(1000, 0);

    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);

    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(240); // 2.0 scale
    f.testwl.move_surface_to_output(id, &output_main);
    f.run();

    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(id, &output_ext);
    f.run();
    assert_eq!(f.satellite.inner.new_scale, Some(1.5));

    f.testwl
        .get_surface_data(id)
        .unwrap()
        .surface
        .leave(&output_main);
    f.testwl.dispatch();
    f.run();
    f.remove_output(output_ext);
    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(120); // 1.0 scale
    f.run();
    f.run();
    // Ignore the old output's last scale update.
    assert_eq!(f.satellite.inner.new_scale, Some(1.5));

    f.testwl.move_surface_to_output(id, &output_main);
    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(240); // 2.0 scale
    f.run();
    f.run();
    assert_eq!(f.satellite.inner.new_scale, Some(2.0));
}

#[track_caller]
fn check_window_and_viewport_size(
    f: &TestFixture<FakeXConnection>,
    window: Window,
    id: testwl::SurfaceId,
    width: u16,
    height: u16,
) {
    let dims = f.connection().window(window).dims;
    assert_eq!((dims.width, dims.height), (width, height), "X window size");
    let data = f.testwl.get_surface_data(id).unwrap();
    let viewport = data.viewport.as_ref().unwrap();
    assert_eq!(
        (viewport.width, viewport.height),
        (width as i32, height as i32),
        "viewport size"
    );
}

#[test]
fn client_side_decorations() {
    let (mut f, compositor) = TestFixture::new_with_compositor();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 100, 100, vec![]);
    f.run();

    check_window_and_viewport_size(&f, window, id, 100, 75);
    let subsurface_id = f.testwl.last_created_surface_id().unwrap();
    assert_ne!(subsurface_id, id);
    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    assert!(data.buffer.is_some());
    let Some(SurfaceRole::Subsurface(subsurface)) = &data.role else {
        panic!("surface was not a subsurface: {:?}", data.role);
    };
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(subsurface.position, testwl::Vec2 { x: 0, y: -bar_h });
    assert_eq!(subsurface.parent, id);
    let subsurface = subsurface.subsurface.clone();

    f.testwl
        .configure_toplevel(id, 100, 100, vec![xdg_toplevel::State::Fullscreen]);
    f.run();
    check_window_and_viewport_size(&f, window, id, 100, 100);

    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    assert!(data.buffer.is_none());

    // Make sure updating the window title does not draw the bar if it should not
    f.satellite
        .set_win_title(window, WmName::WmName("window".into()));
    f.run();
    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    assert!(data.buffer.is_none());

    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ServerSide);
    f.testwl.configure_toplevel(id, 100, 100, vec![]);
    f.run();

    check_window_and_viewport_size(&f, window, id, 100, 100);
    assert!(f.testwl.get_surface_data(subsurface_id).is_none());
    assert!(!subsurface.is_alive());
}

#[test]
fn client_side_decorations_fractional_scale() {
    use super::decoration::DecorationsDataSatellite;

    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let compositor = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl.move_surface_to_output(id, &output);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.run();

    let content_height = 100.0 - f64::from(DecorationsDataSatellite::TITLEBAR_HEIGHT);
    let scales: [(f64, u32); 2] = [(1.5, 180), (1.25, 150)];
    for (scale, preferred) in scales {
        let data = f.testwl.get_surface_data(id).unwrap();
        data.fractional
            .as_ref()
            .expect("Missing fractional scale")
            .preferred_scale(preferred);
        f.testwl.configure_toplevel(id, 100, 100, vec![]);
        f.run();
        f.run();

        let x_width = (100.0 * scale).round() as u16;
        let x_height = (content_height * scale).round() as u16;
        let dims = f.connection().window(window).dims;
        assert_eq!(
            (dims.width, dims.height),
            (x_width, x_height),
            "X window size at scale {scale}"
        );
        let data = f.testwl.get_surface_data(id).unwrap();
        let viewport = data.viewport.as_ref().unwrap();
        assert_eq!(
            (viewport.width, viewport.height),
            (100, content_height as i32),
            "viewport size at scale {scale}"
        );
    }
}

#[test]
fn client_side_decorations_no_global() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.disable_decorations_global();
    });
    let compositor = f.compositor();
    let window = Window::new(1);
    let (buffer, surface) = compositor.create_surface();

    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            x: 0,
            y: 0,
            width: 50,
            height: 50,
        },
        fullscreen: false,
    };

    f.new_window(window, false, data);
    f.map_window(&compositor, window, &surface.obj, &buffer);
    f.run();

    let surfaces = f.testwl.created_surfaces();
    assert_eq!(surfaces.len(), 2);
    let mut toplevel = None;
    let mut subsurface_parent = None;
    for id in surfaces {
        let data = f.testwl.get_surface_data(*id).unwrap();
        match data
            .role
            .as_ref()
            .expect("A surface was created without a role")
        {
            SurfaceRole::Toplevel(_) => {
                toplevel = Some(*id);
            }
            SurfaceRole::Subsurface(sub) => {
                let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
                assert_eq!(sub.position, testwl::Vec2 { x: 0, y: -bar_h });
                subsurface_parent = Some(sub.parent);
            }
            other => panic!("got surface with unexpected role: {other:?}"),
        }
    }

    assert_eq!(toplevel.unwrap(), subsurface_parent.unwrap());
}

#[test]
fn resize_decorations_on_reconfigure() {
    let (mut f, compositor) = TestFixture::new_with_compositor();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 100, 100, vec![]);
    f.run();

    check_window_and_viewport_size(&f, window, id, 100, 75);
    let subsurface_id = f.testwl.last_created_surface_id().unwrap();
    assert_ne!(subsurface_id, id);
    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    let buf_dims = f
        .testwl
        .get_buffer_dimensions(data.buffer.as_ref().expect("Missing buffer for subsurface"));
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(buf_dims, testwl::Vec2 { x: 100, y: bar_h });
    assert!(
        matches!(data.role, Some(SurfaceRole::Subsurface(_))),
        "surface was not a subsurface: {:?}",
        data.role
    );

    // Weston seems to do this when a window is deactivated. Since the stored window data's height
    // is used as a fallback in this case, do not reapply the height reduction from the titlebar.
    f.testwl.configure_toplevel(id, 0, 0, vec![]);
    f.run();
    check_window_and_viewport_size(&f, window, id, 100, 75);

    let dims = WindowDims {
        x: 0,
        y: 0,
        width: 200,
        height: 200,
    };
    f.reconfigure_window(window, dims, false);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    let buf_dims = f
        .testwl
        .get_buffer_dimensions(data.buffer.as_ref().expect("Missing buffer for subsurface"));
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(buf_dims, testwl::Vec2 { x: 200, y: bar_h });
}

#[test]
fn decorations_with_title_on_thin_window() {
    let (mut f, compositor) = TestFixture::new_with_compositor();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 1, 100, vec![]);
    f.run();

    // Asserts no panics occur with not enough space for even a single character of the title
    f.satellite
        .set_win_title(window, WmName::WmName("window".into()));
}

#[test]
fn decorations_max_height_int_max() {
    let (mut f, compositor) = TestFixture::new_with_compositor();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 1, 100, vec![]);
    f.run();

    // When calculating the Wayland max size from the X size hints, the titlebar height is added to
    // the height hint, but obviously this should not overflow the size hint.
    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: None,
            max_size: Some(WinSize {
                width: i32::MAX,
                height: i32::MAX,
            }),
        },
    );
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(
        toplevel.max_size,
        Some(testwl::Vec2 {
            x: i32::MAX,
            y: i32::MAX
        })
    );
}

#[test]
fn test_window_placement_negative_coordinates() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, out_main) = f.new_output(0, 0);
    let (_, out_left) = f.new_output(-1920, 0);

    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);
    f.testwl.configure_toplevel(id, 800, 600, vec![]);
    f.testwl.move_surface_to_output(id, &out_main);
    f.run();
    f.run();

    let dims = f.satellite.connection.windows[&window].dims;
    assert_eq!(
        (dims.x, dims.y, dims.width, dims.height),
        (1920, 0, 800, 600)
    );

    f.testwl.move_surface_to_output(id, &out_left);
    f.run();
    f.run();
    let dims = f.satellite.connection.windows[&window].dims;
    assert_eq!((dims.x, dims.y, dims.width, dims.height), (0, 0, 800, 600));
}

#[test]
fn reconfigure_popup_with_decorations() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, t_id) = f.create_toplevel(&comp, toplevel);

    f.testwl
        .force_decoration_mode(t_id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl
        .configure_toplevel(t_id, 100, 100, vec![xdg_toplevel::State::Activated]);
    f.run();

    let popup = Window::new(2);
    let (_, p_id) = f.create_popup(
        &comp,
        PopupBuilder::new(popup, toplevel, t_id)
            .x(20)
            .y(40)
            .check_size_and_pos(false),
    );

    let surface_data = f.testwl.get_surface_data(p_id).unwrap();
    let pos = &surface_data.popup().positioner_state;
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(
        pos.offset,
        testwl::Vec2 {
            x: 20,
            y: 40 + bar_h
        }
    );

    let new_popup_dims = WindowDims {
        x: 30,
        y: 50,
        width: 50,
        height: 50,
    };
    f.reconfigure_window(popup, new_popup_dims, true);
    f.run();

    let surface_data2 = f.testwl.get_surface_data(p_id).unwrap();
    let pos2 = &surface_data2.popup().positioner_state;
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(
        pos2.offset,
        testwl::Vec2 {
            x: 30,
            y: 50 + bar_h
        }
    );

    f.satellite.set_fullscreen(toplevel, SetState::Add);
    f.run();
    f.run();
    f.reconfigure_window(
        popup,
        WindowDims {
            y: 51,
            ..new_popup_dims
        },
        true,
    );
    f.run();
    let surface = f.testwl.get_surface_data(p_id).unwrap();
    assert_eq!(surface.popup().positioner_state.offset.y, 51);
}

#[test]
fn fullscreen_input_uses_viewport_not_rotated_output_size() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    f.satellite.compositor_scaling = true;

    let (_, _) = f.new_output(0, 0);

    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    f.testwl
        .configure_toplevel(id, 2800, 4480, vec![xdg_toplevel::State::Fullscreen]);
    f.run();

    let window_entity = f
        .satellite
        .inner
        .world
        .query::<&Window>()
        .iter()
        .find(|(_, w)| **w == win)
        .map(|(e, _)| e)
        .unwrap();

    let output_entity = f
        .satellite
        .inner
        .world
        .query::<&super::event::OutputDimensions>()
        .iter()
        .find(|(_, dims)| dims.x == 0 && dims.y == 0)
        .map(|(e, _)| e)
        .unwrap();

    f.satellite
        .inner
        .world
        .insert_one(window_entity, super::event::OnOutput(output_entity))
        .unwrap();

    {
        f.satellite
            .inner
            .world
            .insert_one(
                output_entity,
                super::event::TrueOutputScaleFactor(super::event::OutputScaleFactor::Fractional(
                    1.75,
                )),
            )
            .unwrap();

        let mut dims = f
            .satellite
            .inner
            .world
            .get::<&mut super::event::OutputDimensions>(output_entity)
            .unwrap();
        dims.source = super::event::OutputDimensionsSource::Xdg;
        dims.width = 864;
        dims.height = 1536;
        dims.rotated_90 = true;
    }

    // The surface viewport can be smaller than the output.
    {
        let mut win_data = f
            .satellite
            .inner
            .world
            .get::<&mut super::WindowData>(window_entity)
            .unwrap();
        win_data.attrs.dims.width = 1201;
        win_data.attrs.dims.height = 1602;
    }

    f.satellite
        .inner
        .world
        .get::<&mut super::event::SurfaceScaleFactor>(window_entity)
        .unwrap()
        .0 = 1.25;
    let (scale_x, scale_y) =
        super::event::get_surface_input_scales(&f.satellite.inner.world, window_entity);
    assert_eq!(scale_x, 1201.0 / 961.0);
    assert_eq!(scale_y, 1602.0 / 1282.0);
}

#[test]
fn test_base_scale_override() {
    let (mut f, _comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    f.satellite.inner.base_scale_override = Some(1.0);

    let (_, _) = f.new_output(0, 0);

    let output_entity = f
        .satellite
        .inner
        .world
        .query::<&super::event::OutputDimensions>()
        .iter()
        .map(|(e, _)| e)
        .next()
        .unwrap();

    f.satellite
        .inner
        .world
        .insert_one(
            output_entity,
            super::event::TrueOutputScaleFactor(super::event::OutputScaleFactor::Fractional(1.75)),
        )
        .unwrap();

    f.satellite.inner.updated_outputs.push(output_entity);
    f.satellite.update_compositor_scaling_state();

    assert_eq!(f.satellite.inner.global_scale, 1.0);
}

#[test]
fn input_region_scaling() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);

    let surface_entity = f.satellite.windows[&win];
    f.satellite
        .world
        .get::<&mut super::event::SurfaceScaleFactor>(surface_entity)
        .unwrap()
        .0 = 2.0;

    let region = comp.create_region();
    region
        .send_request(Req::<WlRegion>::Add {
            x: 20,
            y: 40,
            width: 200,
            height: 100,
        })
        .unwrap();

    surface
        .send_request(Req::<WlSurface>::SetInputRegion {
            region: Some(region.obj.clone()),
        })
        .unwrap();
    surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

    f.run();
    f.run();

    let surface_data = f.testwl.get_surface_data(id).unwrap();
    // A scale factor of 2.0 downsamples [20, 40, 200, 100] to [10, 20, 100, 50].
    assert_eq!(surface_data.input_region, Some(vec![(10, 20, 100, 50)]));

    surface
        .send_request(Req::<WlSurface>::SetInputRegion { region: None })
        .unwrap();
    surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

    f.run();
    f.run();

    let surface_data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(surface_data.input_region, None);
}

#[test]
fn input_region_complex_polygon_and_negative_coords() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);

    let surface_entity = f.satellite.windows[&win];
    f.satellite
        .world
        .get::<&mut super::event::SurfaceScaleFactor>(surface_entity)
        .unwrap()
        .0 = 1.5;

    let region = comp.create_region();
    region
        .send_request(Req::<WlRegion>::Add {
            x: -60,
            y: -30,
            width: 60,
            height: 30,
        })
        .unwrap();
    region
        .send_request(Req::<WlRegion>::Add {
            x: 0,
            y: -30,
            width: 60,
            height: 30,
        })
        .unwrap();
    region
        .send_request(Req::<WlRegion>::Add {
            x: 60,
            y: -30,
            width: 60,
            height: 30,
        })
        .unwrap();
    region
        .send_request(Req::<WlRegion>::Subtract {
            x: 10,
            y: -20,
            width: 20,
            height: 10,
        })
        .unwrap();

    surface
        .send_request(Req::<WlSurface>::SetInputRegion {
            region: Some(region.obj.clone()),
        })
        .unwrap();
    surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

    f.run();
    f.run();

    let surface_data = f.testwl.get_surface_data(id).unwrap();
    let rects = surface_data.input_region.as_ref().unwrap();
    let contains = |x, y| {
        rects
            .iter()
            .any(|&(l, t, w, h)| x >= l && x < l + w && y >= t && y < t + h)
    };
    assert!(contains(-40, -20));
    assert!(contains(79, -1));
    assert!(!contains(80, -1));
    // The hole occupies [7,20) x [-13,-7) after scaling.
    assert!(contains(6, -10));
    assert!(!contains(7, -10));
    assert!(!contains(19, -8));
    assert!(contains(20, -8));
    assert!(contains(12, -7));
}

#[test]
fn input_region_keeps_original_mask_when_viewport_changes() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);
    let entity = f.satellite.windows[&win];
    let region = comp.create_region();
    region.add(20, 30, 40, 50);
    surface.set_input_region(Some(&region.obj));
    // Requests take a copy, not a reference to subsequent mutations.
    region.add(2, 2, 2, 2);
    region.destroy();
    surface.commit();
    f.run();
    f.run();
    let mask = |f: &TestFixture<_>| f.testwl.get_surface_data(id).unwrap().input_region.clone();
    assert_eq!(mask(&f), Some(vec![(20, 30, 40, 50)]));

    let set_scale = |f: &mut TestFixture<_>, scale| {
        let world = &mut f.satellite.inner.world;
        world
            .get::<&mut super::event::SurfaceScaleFactor>(entity)
            .unwrap()
            .0 = scale;
        super::event::update_surface_viewport(world, world.query_one(entity).unwrap());
    };
    set_scale(&mut f, 2.0);
    f.run();
    f.run();
    assert_eq!(mask(&f), Some(vec![(20, 30, 40, 50)]));
    surface.commit();
    f.run();
    f.run();
    assert_eq!(mask(&f), Some(vec![(10, 15, 20, 25)]));
    set_scale(&mut f, 1.0);
    surface.commit();
    f.run();
    f.run();
    assert_eq!(mask(&f), Some(vec![(20, 30, 40, 50)]));

    surface.set_input_region(None);
    surface.commit();
    f.run();
    set_scale(&mut f, 2.0);
    surface.commit();
    f.run();
    f.run();
    assert_eq!(mask(&f), None);
}

#[test]
fn popup_input_region_distinguishes_empty_from_null() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let win = Window::new(1);
    let (_, parent) = f.create_toplevel(&comp, win);
    let (surface, id) = f.create_popup(&comp, PopupBuilder::new(Window::new(2), win, parent));
    let region = comp.create_region();
    surface.set_input_region(Some(&region.obj));
    surface.commit();
    f.run();
    f.run();
    assert_eq!(
        f.testwl.get_surface_data(id).unwrap().input_region,
        Some(vec![])
    );
    region.add(1, 2, 3, 4);
    surface.set_input_region(Some(&region.obj));
    surface.commit();
    f.run();
    f.run();
    assert_eq!(
        f.testwl.get_surface_data(id).unwrap().input_region,
        Some(vec![(1, 2, 3, 4)])
    );
    surface.set_input_region(None);
    surface.commit();
    f.run();
    f.run();
    assert_eq!(f.testwl.get_surface_data(id).unwrap().input_region, None);
}

#[test]
fn fractional_layout_rounds_shared_edges() {
    use s_proto::wl_output::Mode;

    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let manager = f.enable_xdg_output();
    let outputs = [0, 1707, 3414].map(|x| {
        let (wl, host) = f.new_output(x, 0);
        let xdg = f.create_xdg_output(&manager, wl.obj.clone());
        let host_xdg = f.testwl.get_xdg_output(&host).unwrap();
        host.mode(Mode::Current, 2560, 1440, 60_000);
        host_xdg.logical_position(x, 0);
        host_xdg.logical_size(1707, 960);
        host.done();
        f.testwl.dispatch();
        f.run();
        (wl, xdg)
    });
    f.run();

    for ((_, xdg), (left, width)) in outputs.iter().zip([(0, 2561), (2561, 2560), (5121, 2561)]) {
        let events = xdg.data.events.lock().unwrap();
        assert_eq!(
            events.iter().rev().find_map(|event| match event {
                zxdg_output_v1::Event::LogicalPosition { x, y } => Some((*x, *y)),
                _ => None,
            }),
            Some((left, 0))
        );
        assert_eq!(
            events.iter().rev().find_map(|event| match event {
                zxdg_output_v1::Event::LogicalSize { width, height } => Some((*width, *height)),
                _ => None,
            }),
            Some((width, 1440))
        );
    }
}

#[test]
fn portrait_125_percent_does_not_override_an_internal_200_percent_output() {
    use super::event::{OutputDimensions, TrueOutputScaleFactor};
    use s_proto::wl_output::{Mode, Subpixel, Transform};

    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let manager = f.enable_xdg_output();
    let (internal, host_internal) = f.new_output(0, 0);
    let (external, host_external) = f.new_output(1600, 0);
    let _internal_xdg = f.create_xdg_output(&manager, internal.obj.clone());
    let external_xdg = f.create_xdg_output(&manager, external.obj.clone());
    let internal_xdg = f.testwl.get_xdg_output(&host_internal).unwrap();
    let host_external_xdg = f.testwl.get_xdg_output(&host_external).unwrap();

    host_internal.mode(Mode::Current, 3200, 2000, 60000);
    internal_xdg.logical_position(0, 0);
    internal_xdg.logical_size(1600, 1000);
    host_internal.done();

    host_external.mode(Mode::Current, 1920, 1080, 60000);
    host_external_xdg.logical_position(1600, 0);
    host_external_xdg.logical_size(1536, 864);
    host_external.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.0);

    // A configuration reload rotates the output without a window on it.
    // Send size first to exercise a different order from initial discovery.
    host_external_xdg.logical_size(864, 1536);
    host_external.geometry(
        1600,
        0,
        0,
        0,
        Subpixel::None,
        "test".into(),
        "portrait".into(),
        Transform::_90,
    );
    host_external.done();
    f.testwl.dispatch();
    f.run();
    f.run();

    let mut outputs = f
        .satellite
        .world
        .query::<(&OutputDimensions, &TrueOutputScaleFactor)>();
    let (_, (_, external_scale)) = outputs
        .iter()
        .find(|(_, (dimensions, _))| dimensions.x == 1600)
        .expect("external output");
    assert_eq!(external_scale.0.get(), 1.25);
    assert_eq!(f.satellite.global_scale, 2.0);
    let events = external_xdg.data.events.lock().unwrap();
    assert_eq!(
        events.iter().rev().find_map(|event| match event {
            zxdg_output_v1::Event::LogicalSize { width, height } => Some((*width, *height)),
            _ => None,
        }),
        Some((1728, 3072))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, zxdg_output_v1::Event::Done))
    );
    assert!(
        external.data.last_event_index.load(Ordering::Relaxed)
            > external_xdg.data.last_event_index.load(Ordering::Relaxed)
    );
}

#[test]
fn mixed_dpi_without_xdg_output_uses_scaled_modes() {
    use s_proto::wl_output::Mode;

    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let (left, left_host) = f.new_output(0, 0);
    left_host.mode(Mode::Current, 1920, 1080, 60_000);
    left_host.scale(1);
    left_host.done();
    let (right, right_host) = f.new_output(1920, 0);
    right_host.mode(Mode::Current, 3840, 2160, 60_000);
    right_host.scale(2);
    right_host.done();
    for _ in 0..4 {
        f.run();
    }

    let last_mode = |output: &TestObject<WlOutput>| {
        output
            .data
            .events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match event {
                wl_output::Event::Mode { width, height, .. } => Some((*width, *height)),
                _ => None,
            })
    };
    assert_eq!(last_mode(&left), Some((3840, 2160)));
    assert_eq!(last_mode(&right), Some((3840, 2160)));
    check_output_position_event(&right, (3840, 0));

    left_host.mode(Mode::Current, 1600, 900, 60_000);
    left_host.done();
    for _ in 0..3 {
        f.run();
    }
    assert_eq!(last_mode(&left), Some((3200, 1800)));
}

#[test]
fn output_position_update_does_not_commit_unchanged_surfaces() {
    use s_proto::wl_output::Mode;

    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let manager = f.enable_xdg_output();
    let (wl, host) = f.new_output(0, 0);
    let _xdg = f.create_xdg_output(&manager, wl.obj.clone());
    let host_xdg = f.testwl.get_xdg_output(&host).unwrap();
    host.mode(Mode::Current, 1920, 1080, 60_000);
    host_xdg.logical_position(0, 0);
    host_xdg.logical_size(1920, 1080);
    host.done();
    f.testwl.dispatch();
    f.run();
    f.run();

    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &host);
    f.run();
    f.run();
    let before = f.testwl.get_surface_data(id).unwrap().commits;
    assert!(before > 0);

    host_xdg.logical_position(10, 0);
    host.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    assert_eq!(f.testwl.get_surface_data(id).unwrap().commits, before);
}

#[test]
fn stale_surface_preference_during_unplug_keeps_the_surviving_scale() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    f.satellite.compositor_scaling = true;
    let comp = f.compositor();
    let (_, low) = f.new_output(0, 0);
    low.scale(1);
    low.done();
    let (_, high) = f.new_output(1000, 0);
    high.scale(2);
    high.done();
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &low);
    f.testwl.move_surface_to_output(id, &high);
    f.run();
    assert_eq!(f.satellite.global_scale, 2.0);
    let fs = f
        .testwl
        .get_surface_data(id)
        .unwrap()
        .fractional
        .clone()
        .unwrap();
    fs.preferred_scale(240);
    f.remove_output(high);
    assert_eq!(f.satellite.global_scale, 1.0);
}

#[test]
fn scale_changes_before_window_association_reach_the_first_configure() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    f.satellite.compositor_scaling = true;
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let (buffer, surface) = comp.create_surface();
    f.run();
    f.run();
    output.scale(2);
    output.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.0);
    let win = Window::new(1);
    f.new_window(
        win,
        false,
        WindowData {
            dims: WindowDims {
                width: 50,
                height: 50,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    f.map_window(&comp, win, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    f.testwl.move_surface_to_output(id, &output);
    f.testwl
        .get_surface_data(id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(240);
    f.testwl
        .configure_toplevel(id, 100, 100, vec![xdg_toplevel::State::Activated]);
    f.run();
    f.run();
    assert_eq!(f.connection().window(win).dims.width, 200);
}

#[test]
fn scale_override_applies_before_and_after_outputs_are_available() {
    let mut f = TestFixture::new_with_options(SetupOptions {
        base_scale: Some(1.5),
        ..Default::default()
    });
    let _compositor = f.compositor();
    assert_eq!(f.satellite.global_scale, 1.5);
    let (_, output) = f.new_output(0, 0);
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
    f.remove_output(output);
    assert_eq!(f.satellite.global_scale, 1.5);
}

#[test]
fn release_output_repositions_remaining_output() {
    let (mut f, _) = TestFixture::new_with_compositor();
    let (left, upstream) = f.new_output(0, 0);
    let (right, _) = f.new_output(1000, 0);
    f.run();
    f.run();
    check_output_position_event(&right, (1000, 0));
    assert!(upstream.is_alive());

    left.obj.release();
    f.run();
    f.run();

    assert!(!upstream.is_alive());
    assert_eq!(f.satellite.world.query::<&WlOutput>().iter().count(), 1);
    check_output_position_event(&right, (0, 0));
}

#[test]
fn rotated_xdg_output_uses_transformed_logical_size_once() {
    use s_proto::wl_output::{Mode, Subpixel, Transform};

    for (scaling, transform_last) in [(true, false), (true, true), (false, false)] {
        let (mut f, _) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = scaling;
        let man = f.enable_xdg_output();
        let (wl, host) = f.new_output(0, 0);
        let xdg = f.create_xdg_output(&man, wl.obj.clone());
        let host_xdg = f.testwl.get_xdg_output(&host).unwrap();
        let rotate = || {
            host.geometry(
                0,
                0,
                0,
                0,
                Subpixel::None,
                "test".into(),
                "portrait".into(),
                Transform::_90,
            );
        };

        if !transform_last {
            rotate();
        }
        host_xdg.logical_position(0, 0);
        host.mode(Mode::Current, 3840, 2160, 60000);
        host_xdg.logical_size(1080, 1920);
        if transform_last {
            rotate();
        }
        host.done();
        f.testwl.dispatch();
        f.run();
        f.run();

        if scaling {
            assert_eq!(f.satellite.global_scale, 2.0);
        }
        let events = xdg.data.events.lock().unwrap();
        let size = events.iter().rev().find_map(|event| match event {
            zxdg_output_v1::Event::LogicalSize { width, height } => Some((*width, *height)),
            _ => None,
        });
        assert_eq!(size, Some((2160, 3840)));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, zxdg_output_v1::Event::Done))
        );
        // Version 3 commits both objects with wl_output.done.
        assert!(matches!(
            wl.data.events.lock().unwrap().last(),
            Some(wl_output::Event::Done)
        ));
        assert!(
            wl.data.last_event_index.load(Ordering::Relaxed)
                > xdg.data.last_event_index.load(Ordering::Relaxed)
        );
    }
}

#[test]
fn fractional_layout_translates_negative_origins_before_rounding() {
    use super::event::{OutputDimensions, X11OutputPosition, recalculate_x11_output_positions};

    let mut world = hecs::World::new();
    let outputs = [(-1463, -540), (0, -540), (-1463, 0)].map(|(x, y)| {
        world.spawn((OutputDimensions {
            x,
            y,
            ..Default::default()
        },))
    });

    recalculate_x11_output_positions(&mut world, true, 1.75);

    let positions = outputs.map(|id| {
        let pos = world.get::<&X11OutputPosition>(id).unwrap();
        (pos.x, pos.y)
    });
    assert_eq!(positions, [(0, 0), (2560, 0), (0, 945)]);
}

#[test]
fn release_after_unplug_removes_the_output_binding() {
    let (mut f, _) = TestFixture::new_with_compositor();
    let (client, output) = f.new_output(0, 0);
    f.run();
    let binding = f
        .satellite
        .world
        .query::<&super::event::OutputDimensions>()
        .iter()
        .next()
        .unwrap()
        .0;
    f.remove_output(output);
    client.obj.release();
    f.run();
    f.run();
    assert!(!f.satellite.world.contains(binding));
}

#[test]
fn xdg_and_wl_output_can_be_destroyed_in_either_order() {
    for xdg_first in [true, false] {
        let (mut f, _) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = true;
        let manager = f.enable_xdg_output();
        let (client, host) = f.new_output(0, 0);
        let xdg = f.create_xdg_output(&manager, client.obj.clone());
        let binding = f
            .satellite
            .world
            .query::<&super::event::OutputDimensions>()
            .iter()
            .next()
            .unwrap()
            .0;
        if xdg_first {
            xdg.destroy();
            f.run();
            client.release();
        } else {
            client.release();
            f.run();
            xdg.destroy();
        }
        f.run();
        f.run();
        assert!(!f.satellite.world.contains(binding));
        f.remove_output(host);
    }
}

#[test]
fn moving_an_output_recomputes_rounded_mode_edges_without_xdg_output() {
    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    f.satellite.base_scale_override = Some(1.5);
    let (_, _anchor) = f.new_output(0, 0);
    f.run();
    let (client, host) = f.new_output(1000, 0);
    host.mode(s_proto::wl_output::Mode::Current, 801, 600, 60_000);
    host.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    let width = || {
        client
            .data
            .events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|evt| match evt {
                wl_output::Event::Mode { width, .. } => Some(*width),
                _ => None,
            })
    };
    assert_eq!(width(), Some(1202));
    f.testwl.move_output(&host, 1001, 0);
    f.run();
    f.run();
    assert_eq!(width(), Some(1201));
}
