mod clientside;
mod decoration;
mod dispatch;
mod event;
pub(crate) mod selection;
#[cfg(test)]
mod tests;

use self::event::*;
use crate::xstate::{
    Decorations, MoveResizeDirection, WinSize, WindowDims, WindowRole, WmHints, WmName,
    WmNormalHints,
};
use crate::{X11Selection, XConnection, timespec_from_millis};
use clientside::MyWorld;
use decoration::{DecorationsData, DecorationsDataSatellite};
use hecs::Entity;
use log::{debug, error, warn};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::Timespec;
use smithay_client_toolkit::activation::ActivationState;
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::{
    Connection, EventQueue, Proxy, QueueHandle,
    globals::{Global, registry_queue_init},
    protocol as client,
};
use wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::{self};
use wayland_protocols::xdg::shell::client::xdg_positioner::ConstraintAdjustment;
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        linux_dmabuf::zv1::{client as c_dmabuf, server as s_dmabuf},
        linux_drm_syncobj::v1::server::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
        pointer_constraints::zv1::{
            client::{zwp_confined_pointer_v1, zwp_locked_pointer_v1},
            server::zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
        },
        relative_pointer::zv1::{
            client::zwp_relative_pointer_v1,
            server::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
        },
        tablet::zv2::client::{
            zwp_tablet_pad_group_v2, zwp_tablet_pad_ring_v2, zwp_tablet_pad_strip_v2,
            zwp_tablet_pad_v2, zwp_tablet_seat_v2, zwp_tablet_tool_v2, zwp_tablet_v2,
        },
        tablet::zv2::server::zwp_tablet_manager_v2::ZwpTabletManagerV2,
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    xdg::{
        shell::client::{
            xdg_popup::XdgPopup,
            xdg_positioner::{Anchor, Gravity, XdgPositioner},
            xdg_surface::XdgSurface,
            xdg_toplevel::{self, XdgToplevel},
            xdg_wm_base::XdgWmBase,
        },
        xdg_output::zv1::server::zxdg_output_manager_v1::ZxdgOutputManagerV1,
    },
    xwayland::shell::v1::server::xwayland_shell_v1::XwaylandShellV1,
};
use wayland_server::protocol::wl_seat::WlSeat;
use wayland_server::{
    Client, DisplayHandle, Resource, WEnum,
    backend::GlobalId,
    protocol::{
        wl_callback::WlCallback, wl_compositor::WlCompositor, wl_output::WlOutput, wl_shm::WlShm,
        wl_surface::WlSurface,
    },
};
use wl_drm::{client::wl_drm::WlDrm as WlDrmClient, server::wl_drm::WlDrm as WlDrmServer};
use xcb::x;

impl From<&x::CreateNotifyEvent> for WindowDims {
    fn from(value: &x::CreateNotifyEvent) -> Self {
        Self {
            x: value.x(),
            y: value.y(),
            width: value.width(),
            height: value.height(),
        }
    }
}

type Request<T> = <T as Resource>::Request;

/// Converts a WEnum from its client side version to its server side version
fn convert_wenum<Client, Server>(wenum: WEnum<Client>) -> Server
where
    u32: From<WEnum<Client>>,
    Server: TryFrom<u32>,
    <Server as TryFrom<u32>>::Error: std::fmt::Debug,
{
    u32::from(wenum).try_into().unwrap()
}

#[derive(Default, Debug)]
struct WindowAttributes {
    accepts_input: bool,
    has_take_focus: bool,
    override_redirect: bool,
    role: WindowRole,
    dims: WindowDims,
    size_hints: Option<WmNormalHints>,
    title: Option<WmName>,
    class: Option<String>,
    group: Option<x::Window>,
    decorations: Option<Decorations>,
    transient_for: Option<x::Window>,
    fullscreen: bool,
}

impl WindowAttributes {
    fn require_wm_focus(&self) -> bool {
        !self.override_redirect && (self.has_take_focus || self.accepts_input)
    }
}

#[derive(Debug, Default, PartialEq, Eq, Copy, Clone)]
struct WindowOutputOffset {
    x: i32,
    y: i32,
}

#[derive(Debug)]
struct WindowData {
    mapped: bool,
    attrs: WindowAttributes,
    output_offset: WindowOutputOffset,
    activation_token: Option<String>,
}

impl WindowData {
    fn new(override_redirect: bool, dims: WindowDims, activation_token: Option<String>) -> Self {
        Self {
            mapped: false,
            attrs: WindowAttributes {
                override_redirect,
                role: WindowRole::new_basic(override_redirect),
                dims,
                ..Default::default()
            },
            output_offset: WindowOutputOffset::default(),
            activation_token,
        }
    }

    fn update_output_offset<C: XConnection>(
        &mut self,
        window: x::Window,
        offset: WindowOutputOffset,
        connection: &mut C,
    ) {
        log::trace!(target: "output_offset", "offset: {offset:?}");
        if offset == self.output_offset {
            return;
        }

        let translate = |position: i16, old: i32, new: i32| {
            (i64::from(position) + i64::from(new) - i64::from(old))
                .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
        };
        let dims = &mut self.attrs.dims;
        dims.x = translate(dims.x, self.output_offset.x, offset.x);
        dims.y = translate(dims.y, self.output_offset.y, offset.y);
        self.output_offset = offset;

        if connection.set_window_dims(window, (*dims).into()) {
            debug!(target: "output_offset", "set {:?} offset to {:?}", window, self.output_offset);
        }
    }
}

struct SurfaceAttach {
    buffer: Option<client::wl_buffer::WlBuffer>,
    x: i32,
    y: i32,
}

#[derive(PartialEq, Eq, Debug)]
struct SurfaceSerial([u32; 2]);

#[derive(Debug)]
enum SurfaceRole {
    Toplevel(Option<ToplevelData>),
    Popup(Option<PopupData>),
}

impl SurfaceRole {
    fn xdg(&self) -> Option<&XdgSurfaceData> {
        match self {
            SurfaceRole::Toplevel(t) => t.as_ref().map(|t| &t.xdg),
            SurfaceRole::Popup(p) => p.as_ref().map(|p| &p.xdg),
        }
    }

    fn xdg_mut(&mut self) -> Option<&mut XdgSurfaceData> {
        match self {
            SurfaceRole::Toplevel(t) => t.as_mut().map(|t| &mut t.xdg),
            SurfaceRole::Popup(p) => p.as_mut().map(|p| &mut p.xdg),
        }
    }

    fn destroy(&mut self) {
        match self {
            SurfaceRole::Toplevel(Some(t)) => {
                if let Some(decoration) = t.decoration.wl.take() {
                    decoration.destroy();
                }
                t.toplevel.destroy();
                t.xdg.surface.destroy();
            }
            SurfaceRole::Popup(Some(p)) => {
                p.positioner.destroy();
                p.popup.destroy();
                p.xdg.surface.destroy();
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
struct XdgSurfaceData {
    surface: XdgSurface,
    configured: bool,
    pending: Option<PendingSurfaceState>,
}

#[derive(Debug)]
struct ToplevelData {
    toplevel: XdgToplevel,
    xdg: XdgSurfaceData,
    fullscreen: bool,
    maximized: bool,
    // Last acknowledged content size, in logical units and excluding our title bar.
    constrained_size: Option<(i32, i32)>,
    decoration: decoration::DecorationsData,
}

#[derive(Debug)]
struct PopupData {
    popup: XdgPopup,
    positioner: XdgPositioner,
    xdg: XdgSurfaceData,
    parent: x::Window,
}

struct PopupParentGeometry {
    dims: WindowDims,
    titlebar_height: i32,
}

impl PopupParentGeometry {
    fn new(dims: WindowDims, role: &SurfaceRole) -> Self {
        // The default xdg window geometry includes our negative-y titlebar
        // subsurface. X11 coordinates, on the other hand, start at the content.
        let titlebar_height = match role {
            SurfaceRole::Toplevel(Some(t)) if !t.fullscreen => t
                .decoration
                .satellite
                .as_ref()
                .map(|_| DecorationsDataSatellite::TITLEBAR_HEIGHT)
                .unwrap_or(0),
            _ => 0,
        };
        Self {
            dims,
            titlebar_height,
        }
    }

    fn offset(&self, dims: WindowDims, scale: f64) -> (i32, i32) {
        let x = i32::from(dims.x) - i32::from(self.dims.x);
        let y = i32::from(dims.y) - i32::from(self.dims.y);
        (
            (x as f64 / scale).round() as i32,
            (y as f64 / scale).round() as i32 + self.titlebar_height,
        )
    }

    fn position(&self, positioner: &XdgPositioner, dims: WindowDims, scale: f64) {
        let size = |n: u16| (f64::from(n) / scale).round().max(1.0) as i32;
        let (x, y) = self.offset(dims, scale);
        positioner.set_offset(x, y);
        positioner.set_size(size(dims.width), size(dims.height));
        positioner.set_anchor_rect(0, 0, size(self.dims.width), size(self.dims.height));
    }

    fn configured_position(&self, dims: WindowDims, scale: f64, x: i32, y: i32) -> (i32, i32) {
        // Only SlideX/SlideY are enabled. Preserve the X11 pixel size and
        // any unslid axis exactly, even if its logical offset was rounded.
        let (requested_x, requested_y) = self.offset(dims, scale);
        let axis = |requested, actual, parent: i16, original: i16, inset: i32| {
            if requested == actual {
                i32::from(original)
            } else {
                let position = f64::from(parent) + (f64::from(actual) - f64::from(inset)) * scale;
                i32::from(position.round() as i16)
            }
        };
        (
            axis(requested_x, x, self.dims.x, dims.x, 0),
            axis(requested_y, y, self.dims.y, dims.y, self.titlebar_height),
        )
    }
}

trait Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>);
}

macro_rules! enum_try_from {
    (
        $(#[$meta:meta])*
        $pub:vis enum $enum:ident {
            $( $variant:ident($ty:ty) ),+
        }
    ) => {
        $(#[$meta])*
        $pub enum $enum {
            $( $variant($ty) ),+
        }

        $(
            impl TryFrom<$enum> for $ty {
                type Error = String;
                fn try_from(value: $enum) -> Result<Self, Self::Error> {
                    enum_try_from!(@variant_match value $enum $variant)
                }
            }

            impl<'a> TryFrom<&'a $enum> for &'a $ty {
                type Error = String;
                fn try_from(value: &'a $enum) -> Result<Self, Self::Error> {
                    enum_try_from!(@variant_match value $enum $variant)
                }
            }

            impl<'a> TryFrom<&'a mut $enum> for &'a mut $ty {
                type Error = String;
                fn try_from(value: &'a mut $enum) -> Result<Self, Self::Error> {
                    enum_try_from!(@variant_match value $enum $variant)
                }
            }

            impl From<$ty> for $enum {
                fn from(value: $ty) -> Self {
                    $enum::$variant(value)
                }
            }
        )+
    };
    (@variant_match $value:ident $enum:ident $variant:ident) => {
        match $value {
            $enum::$variant(obj) => Ok(obj),
            other => Err(format!("wrong variant type: {}", std::any::type_name_of_val(&other)))
        }
    }
}

macro_rules! impl_event {
    (
        $(#[$meta:meta])*
        $pub:vis enum $enum:ident {
            $( $variant:ident($ty:ty) ),+
        }
    ) => {
        enum_try_from! {
            $(#[$meta])*
            $pub enum $enum {
                $( $variant($ty) ),+
            }
        }

        impl Event for $enum {
            fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
                match self {
                    $(
                        Self::$variant(v) => {
                            v.handle(target, state)
                        }
                    ),+
                }
            }
        }
    }
}

impl_event! {
pub(crate) enum ObjectEvent {
    Surface(event::SurfaceEvents),
    Buffer(client::wl_buffer::Event),
    Seat(client::wl_seat::Event),
    Pointer(client::wl_pointer::Event),
    Keyboard(client::wl_keyboard::Event),
    Touch(client::wl_touch::Event),
    Output(event::OutputEvent),
    Drm(wl_drm::client::wl_drm::Event),
    DmabufFeedback(c_dmabuf::zwp_linux_dmabuf_feedback_v1::Event),
    RelativePointer(zwp_relative_pointer_v1::Event),
    LockedPointer(zwp_locked_pointer_v1::Event),
    ConfinedPointer(zwp_confined_pointer_v1::Event),
    TabletSeat(zwp_tablet_seat_v2::Event),
    Tablet(zwp_tablet_v2::Event),
    TabletPad(zwp_tablet_pad_v2::Event),
    TabletTool(zwp_tablet_tool_v2::Event),
    TabletPadGroup(zwp_tablet_pad_group_v2::Event),
    TabletPadRing(zwp_tablet_pad_ring_v2::Event),
    TabletPadStrip(zwp_tablet_pad_strip_v2::Event)
}
}

fn handle_new_globals<'a, S: X11Selection + 'static>(
    globals_map: &mut HashMap<GlobalName, (Global, GlobalId)>,
    dh: &DisplayHandle,
    globals: impl IntoIterator<Item = &'a Global>,
) {
    for global in globals {
        macro_rules! server_global {
            ($($global:ty),+) => {
                match global.interface {
                    $(
                        ref x if x == <$global>::interface().name => {
                            let version = u32::min(global.version, <$global>::interface().version);
                            let global_id = dh.create_global::<InnerServerState<S>, $global, Global>(version, global.clone());
                            globals_map.insert(GlobalName(global.name), (global.clone(), global_id));
                        }
                    )+
                    _ => {}
                }
            }
        }

        server_global![
            WlCompositor,
            WlShm,
            WlSeat,
            WlOutput,
            ZwpRelativePointerManagerV1,
            WlDrmServer,
            s_dmabuf::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
            ZxdgOutputManagerV1,
            ZwpPointerConstraintsV1,
            ZwpTabletManagerV2,
            WpLinuxDrmSyncobjManagerV1
        ];
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub(super) struct GlobalName(pub(super) u32);

struct FocusData {
    window: x::Window,
    output_name: Option<String>,
    is_popup: bool,
    has_take_focus: bool,
}

#[derive(Copy, Clone, Default)]
struct GlobalOutputOffsetDimension {
    owner: Option<Entity>,
    value: i32,
}

#[derive(Copy, Clone)]
struct GlobalOutputOffset {
    x: GlobalOutputOffsetDimension,
    y: GlobalOutputOffsetDimension,
}

/// The state of the X11 connection before XState has been fully initialized.
/// It implements XConnection minimally, gracefully doing nothing but logging the called functions.
pub struct NoConnection<S: X11Selection + 'static> {
    _p: std::marker::PhantomData<S>,
}
impl<S: X11Selection> XConnection for NoConnection<S> {
    type X11Selection = S;
    fn focus_window(&mut self, _: x::Window, _: Option<String>) {
        debug!("could not focus window without XWayland initialized");
    }
    fn send_take_focus(&mut self, _: x::Window) {
        debug!("could not send take focus without XWayland initialized");
    }
    fn close_window(&mut self, _: x::Window) {
        debug!("could not close window without XWayland initialized");
    }
    fn unmap_window(&mut self, _: x::Window) {
        debug!("could not unmap window without XWayland initialized");
    }
    fn raise_to_top(&mut self, _: x::Window) {
        debug!("could not raise window to top without XWayland initialized");
    }
    fn set_fullscreen(&mut self, _: x::Window, _: bool) {
        debug!("could not toggle fullscreen without XWayland initialized");
    }
    fn set_window_dims(&mut self, _: x::Window, _: crate::server::PendingSurfaceState) -> bool {
        debug!("could not set window dimensions without XWayland initialized");
        false
    }
}

pub struct ServerState<C: XConnection> {
    inner: InnerServerState<C::X11Selection>,
    pub(crate) connection: C,
}
impl<C: XConnection> Deref for ServerState<C> {
    type Target = InnerServerState<C::X11Selection>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl<C: XConnection> DerefMut for ServerState<C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

pub struct InnerServerState<S: X11Selection> {
    dh: DisplayHandle,
    windows: HashMap<x::Window, Entity>,
    pids: HashSet<u32>,

    world: MyWorld,
    queue: EventQueue<MyWorld>,
    qh: QueueHandle<MyWorld>,
    globals_map: HashMap<GlobalName, (Global, GlobalId)>,
    client: Client,
    to_focus: Option<FocusData>,
    unfocus: bool,
    last_focused_toplevel: Option<x::Window>,
    last_hovered: Option<x::Window>,

    xdg_wm_base: XdgWmBase,
    compositor: client::wl_compositor::WlCompositor,
    subcompositor: WlSubcompositor,
    shm: client::wl_shm::WlShm,
    viewporter: WpViewporter,
    fractional_scale: Option<WpFractionalScaleManagerV1>,
    decoration_manager: Option<ZxdgDecorationManagerV1>,
    selection_states: selection::SelectionStates<S>,
    last_kb_serial: Option<(client::wl_seat::WlSeat, u32)>,
    activation_state: Option<ActivationState>,
    global_output_offset: GlobalOutputOffset,
    global_offset_updated: bool,
    updated_outputs: Vec<Entity>,
    new_scale: Option<f64>,
    pub(in crate::server) global_scale: f64,
    pub(in crate::server) compositor_scaling: bool,
    pub(in crate::server) base_scale_override: Option<f64>,
}

impl<S: X11Selection> ServerState<NoConnection<S>> {
    pub(crate) fn new(
        mut dh: DisplayHandle,
        server_connection: Option<UnixStream>,
        client: UnixStream,
        compositor_scaling: bool,
        base_scale_override: Option<f64>,
    ) -> Self {
        let connection = if let Some(stream) = server_connection {
            Connection::from_socket(stream).unwrap()
        } else {
            Connection::connect_to_env().unwrap()
        };

        let (global_list, queue) = registry_queue_init::<MyWorld>(&connection).unwrap();
        let qh = queue.handle();

        let xdg_wm_base = global_list
            .bind::<XdgWmBase, _, _>(&qh, 2..=6, ())
            .expect("Could not bind xdg_wm_base");

        if xdg_wm_base.version() < 3 {
            warn!(
                "xdg_wm_base version 2 detected. Popup repositioning will not work, and some popups may not work correctly."
            );
        }

        let compositor = global_list
            .bind::<client::wl_compositor::WlCompositor, _, _>(&qh, 4..=6, ())
            .expect("Could not bind wl_compositor");

        let subcompositor = global_list
            .bind::<WlSubcompositor, _, _>(&qh, 1..=1, ())
            .expect("Could not bind wl_subcompositor");

        let shm = global_list
            .bind::<client::wl_shm::WlShm, _, _>(&qh, 1..=1, ())
            .expect("Could not bind wl_shm");

        let viewporter = global_list
            .bind::<WpViewporter, _, _>(&qh, 1..=1, ())
            .expect("Could not bind wp_viewporter");

        let fractional_scale = global_list
            .bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())
            .inspect_err(|e| {
                warn!(
                    "Couldn't bind fractional scale manager: {e}. Fractional scaling will not work."
                )
            })
            .ok();

        let activation_state = ActivationState::bind(&global_list, &qh)
            .inspect_err(|e| {
                warn!("Could not bind xdg activation ({e:?}). Windows might not receive focus depending on compositor focus stealing policy.")
            })
            .ok();

        let decoration_manager = global_list
            .bind::<ZxdgDecorationManagerV1, _, _>(&qh, 1..=1, ())
            .ok();

        let selection_states = selection::SelectionStates::new(&global_list, &qh);

        dh.create_global::<InnerServerState<S>, XwaylandShellV1, _>(1, ());

        let mut globals_map = HashMap::new();
        global_list
            .contents()
            .with_list(|globals| handle_new_globals::<S>(&mut globals_map, &dh, globals));

        let world = MyWorld::new(global_list);
        let client = dh.insert_client(client, std::sync::Arc::new(())).unwrap();
        let base_scale_override = base_scale_override
            .filter(|scale| compositor_scaling && scale.is_finite())
            .map(|scale| scale.clamp(1.0, 8.0));

        let inner = InnerServerState {
            windows: HashMap::new(),
            pids: HashSet::new(),
            client,
            queue,
            qh,
            globals_map,
            dh,
            to_focus: None,
            unfocus: false,
            last_focused_toplevel: None,
            last_hovered: None,
            xdg_wm_base,
            compositor,
            subcompositor,
            shm,
            viewporter,
            fractional_scale,
            selection_states,
            last_kb_serial: None,
            activation_state,
            global_output_offset: GlobalOutputOffset {
                x: GlobalOutputOffsetDimension {
                    owner: None,
                    value: 0,
                },
                y: GlobalOutputOffsetDimension {
                    owner: None,
                    value: 0,
                },
            },
            global_offset_updated: false,
            updated_outputs: Vec::new(),
            new_scale: base_scale_override,
            global_scale: base_scale_override.unwrap_or(1.0),
            compositor_scaling,
            base_scale_override,
            decoration_manager,
            world,
        };
        Self {
            inner,
            connection: NoConnection {
                _p: std::marker::PhantomData,
            },
        }
    }

    pub(crate) fn upgrade_connection<C>(self, connection: C) -> ServerState<C>
    where
        C: XConnection<X11Selection = S>,
    {
        ServerState {
            inner: self.inner,
            connection,
        }
    }
}

impl<C: XConnection> ServerState<C> {
    pub fn run(&mut self) {
        if let Some(r) = self.queue.prepare_read() {
            let fd = r.connection_fd();
            let pollfd = PollFd::new(&fd, PollFlags::IN);
            let timeout = timespec_from_millis(0);
            if poll(&mut [pollfd], Some(&timeout)).unwrap() > 0 {
                let _ = r.read();
            }
        }
        let state = self.deref_mut();
        state
            .queue
            .dispatch_pending(&mut state.world)
            .expect("Failed dispatching client side Wayland events");
        self.handle_clientside_events();
    }

    pub(crate) fn handle_clientside_events(&mut self) {
        self.handle_globals();

        for (target, event) in self.world.read_events() {
            if !self.world.contains(target) {
                warn!("could not handle clientside event: stale object");
                continue;
            }
            event.handle(target, self);
        }

        let pending: Vec<_> = self
            .world
            .query_mut::<(&x::Window, &WindowData, &PendingWindowConfigure)>()
            .into_iter()
            .map(|(entity, (window, data, _))| (entity, *window, data.attrs.dims))
            .collect();
        for (entity, window, dims) in pending {
            self.connection.set_window_dims(window, dims.into());
            self.world
                .remove_one::<PendingWindowConfigure>(entity)
                .unwrap();
        }

        if self.global_output_offset.x.owner.is_none()
            || self.global_output_offset.y.owner.is_none()
        {
            self.calc_global_output_offset();
            self.global_offset_updated = true;
        }
        if self.global_offset_updated {
            let comp_scaling = self.compositor_scaling;
            let glob_scale = self.global_scale;
            recalculate_x11_output_positions(&mut self.world, comp_scaling, glob_scale);
            debug!(
                target: "output_offset",
                "updated global output offset: {}x{}",
                self.global_output_offset.x.value, self.global_output_offset.y.value
            );
            let state = &self.inner;
            for (e, _) in state.world.query::<&WlOutput>().iter() {
                event::update_global_output_offset(
                    e,
                    &state.global_output_offset,
                    &state.world,
                    &mut self.connection,
                );
            }
            self.global_offset_updated = false;
        }

        self.update_compositor_scaling_state();

        {
            if let Some(FocusData {
                window,
                output_name,
                is_popup,
                has_take_focus,
            }) = self.to_focus.take()
            {
                debug!(
                    "focusing (take_focus={has_take_focus:?}) {} {window:?}",
                    if is_popup { "popup" } else { "window" }
                );
                if is_popup {
                    if has_take_focus {
                        self.connection.send_take_focus(window);
                    } else {
                        self.connection.focus_window(window, output_name);
                    }
                } else {
                    self.connection.focus_window(window, output_name);
                    if has_take_focus {
                        self.connection.send_take_focus(window);
                    }
                    if let Some(entity) = self.windows.get(&window)
                        && self.world.get::<&SurfaceRole>(*entity).is_ok()
                    {
                        self.last_focused_toplevel = Some(window);
                    }
                }
            } else if self.unfocus {
                self.connection.focus_window(x::WINDOW_NONE, None);
            }
            self.unfocus = false;
        }

        self.handle_selection_events();
        self.handle_activations();
        if let Err(e) = self.queue.flush() {
            match e {
                wayland_client::backend::WaylandError::Io(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    let fd = PollFd::new(&self.queue, PollFlags::OUT);
                    match poll(
                        &mut [fd],
                        Some(&Timespec {
                            tv_sec: 0,
                            tv_nsec: Duration::from_millis(50).as_nanos() as _,
                        }),
                    ) {
                        Ok(0) => {
                            error!(
                                "Failed to flush clientside events (timeout)! Will try again later."
                            );
                        }
                        Ok(_) => {
                            self.queue.flush().unwrap();
                        }
                        Err(e) => {
                            error!(
                                "Failed to flush clientside events ({e})! Will try again later."
                            );
                        }
                    }
                }
                other => {
                    panic!("Failed flushing clientside events: {other:#?}");
                }
            }
        }
    }

    fn close_x_window(&mut self, window: x::Window) {
        debug!("sending close request to {window:?}");
        self.connection.close_window(window);
        if self.last_focused_toplevel == Some(window) {
            self.last_focused_toplevel.take();
        }
        if self.last_hovered == Some(window) {
            self.last_hovered.take();
        }
    }

    // A change on a different output need not trigger another xdg configure.
    fn rescale_constrained_toplevels(&mut self, scale: f64) {
        let mut query = self
            .inner
            .world
            .query::<(&x::Window, &mut WindowData, &SurfaceRole)>();
        for (_, (window, data, role)) in query.iter() {
            let SurfaceRole::Toplevel(Some(toplevel)) = role else {
                continue;
            };
            let Some((width, height)) = toplevel.constrained_size else {
                continue;
            };
            let dims = &mut data.attrs.dims;
            let width = event::configured_dimension(width, scale);
            let height = event::configured_dimension(height, scale);
            if (width, height) == (dims.width, dims.height) {
                continue;
            }
            let pending = PendingSurfaceState {
                x: dims.x.into(),
                y: dims.y.into(),
                width: width.into(),
                height: height.into(),
            };
            if self.connection.set_window_dims(*window, pending) {
                dims.width = width;
                dims.height = height;
            }
        }
    }

    fn refresh_compositor_surfaces(&mut self, scale: f64) {
        self.rescale_constrained_toplevels(scale);
        let mut query = self
            .world
            .query::<(&mut SurfaceScaleFactor, Option<&WindowData>)>()
            .with::<(&WlSurface, &WpViewport)>();
        let surfaces: Vec<_> = query
            .iter()
            .filter_map(|(surface, (factor, window))| {
                if factor.0 == scale {
                    return None;
                }
                factor.0 = scale;
                // A surface may receive its X11 window only after the scale change.
                window.map(|_| surface)
            })
            .collect();
        drop(query);
        for surface in surfaces {
            update_surface_viewport(&self.world, self.world.query_one(surface).unwrap());
            if let Ok(client_surface) = self.world.get::<&client::wl_surface::WlSurface>(surface) {
                client_surface.commit();
            }
        }
    }

    fn update_compositor_scaling_state(&mut self) {
        let mut updated = std::mem::take(&mut self.updated_outputs);
        if updated.is_empty() {
            return;
        }

        if !self.compositor_scaling {
            updated.sort_unstable();
            updated.dedup();
            for output in updated {
                event::update_window_output_offsets(
                    output,
                    &self.inner.global_output_offset,
                    &self.inner.world,
                    &mut self.connection,
                );
                let Ok(output_scale) = self.world.get::<&OutputScaleFactor>(output) else {
                    continue;
                };
                let mut surface_query = self
                    .world
                    .query::<(&OnOutput, &mut SurfaceScaleFactor)>()
                    .with::<(&WindowData, &WlSurface)>();

                let mut surfaces = vec![];
                for (surface, (OnOutput(s_output), surface_scale)) in surface_query.iter() {
                    if *s_output == output {
                        surface_scale.0 = output_scale.get();
                        surfaces.push(surface);
                    }
                }

                drop(surface_query);
                for surface in surfaces {
                    update_surface_viewport(&self.world, self.world.query_one(surface).unwrap());
                }
            }
        }

        let mut outputs = self
            .world
            .query_mut::<&event::TrueOutputScaleFactor>()
            .into_iter()
            .map(|(_, factor)| factor.0.get());
        let Some(first) = outputs.next() else {
            let scale = self.base_scale_override.unwrap_or(1.0);
            if self.compositor_scaling && self.global_scale != scale {
                self.global_scale = scale;
                self.new_scale = Some(scale);
                self.refresh_compositor_surfaces(scale);
            }
            return;
        };
        let (min, max) = outputs.fold((first, first), |(min, max), scale| {
            (min.min(scale), max.max(scale))
        });
        let scale = if self.compositor_scaling {
            self.base_scale_override.unwrap_or(max)
        } else {
            min
        };
        let changed = self.global_scale != scale;
        if changed && min != max {
            debug!("Mixed output scales detected, choosing scale ({scale}x)");
        }
        self.global_scale = scale;
        self.new_scale = Some(scale);

        if self.compositor_scaling {
            if changed {
                self.refresh_compositor_surfaces(scale);
            }
            for (_, output_scale) in self
                .world
                .query_mut::<&mut OutputScaleFactor>()
                .with::<&WlOutput>()
            {
                *output_scale = OutputScaleFactor::Fractional(scale);
            }
            self.publish_compositor_output_layout(scale);
        }
    }

    fn publish_compositor_output_layout(&mut self, scale: f64) {
        recalculate_x11_output_positions(&mut self.inner.world, true, scale);

        let outputs_list: Vec<_> = self
            .inner
            .world
            .query::<&WlOutput>()
            .iter()
            .map(|(e, _)| e)
            .collect();
        for e in outputs_list {
            event::update_window_output_offsets(
                e,
                &self.inner.global_output_offset,
                &self.inner.world,
                &mut self.connection,
            );
        }

        for (output, (dimensions, server_output)) in self
            .world
            .query::<(&event::OutputDimensions, &WlOutput)>()
            .iter()
        {
            let (scaled_x, scaled_y) = self
                .world
                .get::<&event::X11OutputPosition>(output)
                .map(|pos| (pos.x, pos.y))
                .unwrap();
            if let event::OutputDimensionsSource::Wl {
                physical_width,
                physical_height,
                subpixel,
                make,
                model,
                transform,
            } = &dimensions.source
            {
                server_output.geometry(
                    scaled_x,
                    scaled_y,
                    *physical_width,
                    *physical_height,
                    convert_wenum(*subpixel),
                    make.clone(),
                    model.clone(),
                    convert_wenum(*transform),
                );
            }
            if dimensions.physical_mode_width > 0 && dimensions.physical_mode_height > 0 {
                let (width, height) = dimensions.x11_mode_size(output, &self.inner);
                server_output.mode(
                    convert_wenum(dimensions.mode_flags),
                    width,
                    height,
                    dimensions.refresh,
                );
            }
            if self.fractional_scale.is_none() {
                server_output.scale(1);
            }
            if let Ok(xdg_server) = self.world.get::<&wayland_protocols::xdg::xdg_output::zv1::server::zxdg_output_v1::ZxdgOutputV1>(output) {
                xdg_server.logical_position(scaled_x, scaled_y);
                let (width, height) = dimensions.x11_logical_size(scale, &self.global_output_offset);
                if width > 0 && height > 0 {
                    xdg_server.logical_size(width, height);
                }
                if xdg_server.version() < 3 {
                    xdg_server.done();
                }
            }
            // xdg-output v3 commits both interfaces with wl_output.done.
            server_output.done();
        }
    }
}

impl<S: X11Selection + 'static> InnerServerState<S> {
    pub(crate) fn clientside_fd(&self) -> BorrowedFd<'_> {
        self.queue.as_fd()
    }

    fn handle_globals(&mut self) {
        let globals = std::mem::take(&mut self.world.new_globals);
        handle_new_globals::<S>(&mut self.globals_map, &self.dh, &globals);

        let globals = std::mem::take(&mut self.world.removed_globals);
        for global in globals {
            let Some((global_struct, global_id)) = self.globals_map.remove(&global) else {
                debug!("ignoring removal of unknown global {global:?}");
                continue;
            };
            self.dh.disable_global::<InnerServerState<S>>(global_id);
            if global_struct.interface == <WlOutput>::interface().name {
                self.remove_output(global);
            }
        }
    }

    fn restore_fallback_scale(&self, surface: Entity, output: Entity) {
        // Only the legacy fractional path tracks the monitor through its surface.
        if self.compositor_scaling || self.fractional_scale.is_none() {
            return;
        }
        if let (Ok(scale), Ok(query)) = (
            self.world.get::<&SurfaceScaleFactor>(surface),
            self.world.query_one(output),
        ) {
            let _ = event::update_output_scale(
                query,
                OutputScaleFactor::Fractional(scale.0),
                self.compositor_scaling,
                self.global_scale,
            );
        }
    }

    fn remove_output(&mut self, global: GlobalName) {
        let bindings: Vec<_> = self
            .world
            .query_mut::<(&WlOutput, &GlobalName)>()
            .into_iter()
            .filter_map(|(entity, (_, name))| (*name == global).then_some(entity))
            .collect();
        for entity in bindings {
            self.detach_output(entity);
        }
    }

    fn detach_output(&mut self, entity: Entity) {
        if self
            .world
            .remove::<(
                OutputScaleFactor,
                event::TrueOutputScaleFactor,
                OutputDimensions,
            )>(entity)
            .is_err()
        {
            return;
        }
        self.updated_outputs.push(entity);
        let _ = self.world.remove_one::<event::X11OutputPosition>(entity);

        // Leave the old offset intact until the layout pass can move the X11 window.
        let mut fallback = Vec::new();
        for (surface, (on_output, mut entered)) in self
            .world
            .query_mut::<(Option<&OnOutput>, Option<&mut event::EnteredOutputs>)>()
        {
            if let Some(entered) = &mut entered {
                entered.outputs.retain(|&output| output != entity);
            }
            if on_output.is_some_and(|current| current.0 == entity) {
                let next = entered.and_then(|entered| entered.outputs.first().copied());
                fallback.push((surface, next));
            }
        }
        for (surface, next) in fallback {
            if let Some(output) = next {
                self.world.insert_one(surface, OnOutput(output)).unwrap();
                self.updated_outputs.push(output);
                self.restore_fallback_scale(surface, output);
            } else {
                let _ = self.world.remove_one::<OnOutput>(surface);
            }
        }
        if self.global_output_offset.x.owner == Some(entity) {
            self.global_offset_updated = true;
            self.global_output_offset.x.owner = None;
        }
        if self.global_output_offset.y.owner == Some(entity) {
            self.global_offset_updated = true;
            self.global_output_offset.y.owner = None;
        }
    }

    pub(crate) fn new_window(
        &mut self,
        window: x::Window,
        override_redirect: bool,
        dims: WindowDims,
        pid: Option<u32>,
    ) {
        let activation_token = pid
            .filter(|pid| self.pids.insert(*pid))
            .and_then(|pid| std::fs::read(format!("/proc/{pid}/environ")).ok())
            .and_then(|environ| {
                environ
                    .split(|byte| *byte == 0)
                    .find_map(|line| line.strip_prefix(b"XDG_ACTIVATION_TOKEN="))
                    .and_then(|token| String::from_utf8(token.to_vec()).ok())
            });

        let id = self.world.spawn((
            window,
            WindowData::new(override_redirect, dims, activation_token),
        ));

        self.windows.insert(window, id);
    }

    pub(crate) fn set_override_redirect(&mut self, window: x::Window, override_redirect: bool) {
        let Some(id) = self.windows.get(&window).copied() else {
            debug!(
                "not setting override_redirect {override_redirect} for unknown window {window:?}"
            );
            return;
        };

        self.world
            .get::<&mut WindowData>(id)
            .unwrap()
            .attrs
            .override_redirect = override_redirect;
    }

    pub(crate) fn set_window_role(&mut self, window: x::Window, role: WindowRole) {
        let Some(id) = self.windows.get(&window).copied() else {
            debug!("not setting role {role:?} for unknown window {window:?}");
            return;
        };

        self.world.get::<&mut WindowData>(id).unwrap().attrs.role = role;
    }

    pub(crate) fn set_win_title(&mut self, window: x::Window, name: WmName) {
        let Some(data) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
        else {
            debug!("not setting title for unknown window {window:?}");
            return;
        };

        let mut win = data.get::<&mut WindowData>().unwrap();

        let new_title = match &mut win.attrs.title {
            Some(w) => {
                if matches!(w, WmName::NetWmName(_)) && matches!(name, WmName::WmName(_)) {
                    debug!(
                        "skipping setting window name to {name:?} because a _NET_WM_NAME title is already set"
                    );
                    None
                } else {
                    debug!("setting {window:?} title to {name:?}");
                    *w = name;
                    Some(w)
                }
            }
            None => Some(win.attrs.title.insert(name)),
        };

        let Some(title) = new_title else {
            return;
        };

        if let Some(mut role) = data.get::<&mut SurfaceRole>()
            && let SurfaceRole::Toplevel(Some(data)) = &mut *role
        {
            data.toplevel.set_title(title.name().to_string());
            if let Some(d) = &mut data.decoration.satellite {
                d.set_title(&self.world, title.name());
            }
        }
    }

    pub(crate) fn set_win_class(&mut self, window: x::Window, class: String) {
        let Some(data) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
        else {
            debug!("not setting class for unknown window {window:?}");
            return;
        };

        let mut win = data.get::<&mut WindowData>().unwrap();

        let class = win.attrs.class.insert(class);
        if let Some(role) = data.get::<&SurfaceRole>()
            && let SurfaceRole::Toplevel(Some(data)) = &*role
        {
            data.toplevel.set_app_id(class.to_string());
        }
    }

    pub(crate) fn set_win_hints(&mut self, window: x::Window, hints: WmHints) {
        let Some(id) = self.windows.get(&window).copied() else {
            debug!("not setting hints for unknown window {window:?}");
            return;
        };

        let attrs = &mut self.world.get::<&mut WindowData>(id).unwrap().attrs;
        attrs.group = hints.window_group;
        attrs.accepts_input = hints.accepts_input;
    }

    pub(crate) fn set_take_focus(&mut self, window: x::Window, has_take_focus: bool) {
        let Some(id) = self.windows.get(&window).copied() else {
            debug!("not setting hints for unknown window {window:?}");
            return;
        };

        let attrs = &mut self.world.get::<&mut WindowData>(id).unwrap().attrs;
        attrs.has_take_focus = has_take_focus;
    }

    pub(crate) fn set_size_hints(&mut self, window: x::Window, hints: WmNormalHints) {
        let Some(data) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
        else {
            debug!("not setting size hints for unknown window {window:?}");
            return;
        };

        let mut win = data.get::<&mut WindowData>().unwrap();

        if win.attrs.size_hints.is_none_or(|h| h != hints) {
            debug!("setting {window:?} hints {hints:?}");
            let mut query = data.query::<(&SurfaceRole, &SurfaceScaleFactor)>();
            if let Some((SurfaceRole::Toplevel(Some(data)), scale_factor)) = query.get() {
                event::update_size_hints(data, &hints, scale_factor.0);
            }
            win.attrs.size_hints = Some(hints);
        }
    }

    pub(crate) fn set_win_decorations(&mut self, window: x::Window, decorations: Decorations) {
        let Some(data) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
        else {
            debug!("not setting decorations for unknown window {window:?}");
            return;
        };

        let mut win = data.get::<&mut WindowData>().unwrap();

        if win.attrs.decorations != Some(decorations) {
            debug!("setting {window:?} decorations {decorations:?}");
            if let Some(role) = data.get::<&SurfaceRole>()
                && let SurfaceRole::Toplevel(Some(data)) = &*role
                && let Some(decoration) = &data.decoration.wl
            {
                decoration.set_mode(decorations.into());
            }
            win.attrs.decorations = Some(decorations);
        }
    }

    pub(crate) fn set_window_serial(&mut self, window: x::Window, serial: [u32; 2]) {
        let Some(id) = self.windows.get(&window).copied() else {
            warn!("Tried to set serial for unknown window {window:?}");
            return;
        };

        self.world.insert(id, (SurfaceSerial(serial),)).unwrap();
    }

    pub(crate) fn can_change_position(&self, window: x::Window) -> bool {
        let Some(win) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
            .map(|data| data.get::<&WindowData>().unwrap())
        else {
            return true;
        };

        !win.mapped || win.attrs.role.is_popup()
    }

    pub(crate) fn reconfigure_window(&mut self, event: x::ConfigureNotifyEvent) {
        let Some((mut win, data)) = self
            .windows
            .get(&event.window())
            .copied()
            .and_then(|id| self.world.entity(id).ok())
            .and_then(|d| Some((d.get::<&mut WindowData>()?, d)))
        else {
            debug!("not reconfiguring unknown window {:?}", event.window());
            return;
        };

        let dims = WindowDims {
            x: event.x(),
            y: event.y(),
            width: event.width(),
            height: event.height(),
        };
        if dims == win.attrs.dims {
            return;
        } else if win.attrs.role.is_popup() {
            win.attrs.dims = dims;
        }

        debug!("Reconfiguring {:?} {:?}", event.window(), dims);

        if !win.mapped {
            win.attrs.dims = dims;
            return;
        }

        drop(win);

        if self.xdg_wm_base.version() < 3 {
            return;
        }

        let mut query = data.query::<(&SurfaceRole, &SurfaceScaleFactor)>();
        let Some((role, scale_factor)) = query.get() else {
            return;
        };

        match role {
            SurfaceRole::Popup(Some(popup)) => {
                let Some(parent) = self.popup_parent_geometry(popup.parent) else {
                    return;
                };
                parent.position(&popup.positioner, dims, scale_factor.0);
                popup.popup.reposition(&popup.positioner, 0);

                drop(query);
                let mut win = data.get::<&mut WindowData>().unwrap();
                win.attrs.dims = dims;
                drop(win);
                update_surface_viewport(&self.world, self.world.query_one(data.entity()).unwrap());
            }
            SurfaceRole::Toplevel(Some(_)) => {
                drop(query);
                let mut win = data.get::<&mut WindowData>().unwrap();
                win.attrs.dims.width = dims.width;
                win.attrs.dims.height = dims.height;
                drop(win);
                update_surface_viewport(&self.world, self.world.query_one(data.entity()).unwrap());
            }
            other => warn!("Non popup ({other:?}) being reconfigured, behavior may be off."),
        }
    }

    pub(crate) fn map_window(&mut self, window: x::Window) {
        debug!("mapping {window:?}");

        let Some(mut win) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
            .map(|data| data.get::<&mut WindowData>().unwrap())
        else {
            debug!("not mapping unknown window {window:?}");
            return;
        };

        win.mapped = true;
    }

    pub(crate) fn unmap_window(&mut self, window: x::Window) {
        let entity = self.windows.get(&window).copied();

        {
            let Some(data) = entity.and_then(|id| self.world.entity(id).ok()) else {
                return;
            };

            let mut win = data.get::<&mut WindowData>().unwrap();
            if !win.mapped {
                return;
            }
            debug!("unmapping {window:?}");

            if matches!(self.last_focused_toplevel, Some(x) if x == window) {
                self.last_focused_toplevel.take();
            }
            if self.last_hovered == Some(window) {
                self.last_hovered.take();
            }
            win.mapped = false;
        }

        if let Ok(mut role) = self.world.remove_one::<SurfaceRole>(entity.unwrap()) {
            role.destroy();
        }
    }

    /// Returns the window to restore focus to when the active window is unmapped.
    /// If a toplevel was previously focused, returns it; otherwise returns `WINDOW_NONE`.
    pub(crate) fn focus_restore_target(&self) -> x::Window {
        self.last_focused_toplevel.unwrap_or(x::WINDOW_NONE)
    }

    pub(crate) fn set_fullscreen(&mut self, window: x::Window, state: super::xstate::SetState) {
        let Some(data) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
        else {
            warn!("Tried to set unknown window {window:?} fullscreen");
            return;
        };

        let Some(role) = data.get::<&SurfaceRole>() else {
            warn!("Tried to set window without role fullscreen: {window:?}");
            return;
        };

        let SurfaceRole::Toplevel(Some(toplevel)) = &*role else {
            warn!("Tried to set an unmapped toplevel or non toplevel fullscreen: {window:?}");
            return;
        };

        use crate::xstate::SetState;
        match state {
            SetState::Add => toplevel.toplevel.set_fullscreen(None),
            SetState::Remove => toplevel.toplevel.unset_fullscreen(),
            SetState::Toggle => {
                if toplevel.fullscreen {
                    toplevel.toplevel.unset_fullscreen()
                } else {
                    toplevel.toplevel.set_fullscreen(None)
                }
            }
        }
    }

    pub(crate) fn set_transient_for(&mut self, window: x::Window, parent: x::Window) {
        let Some(mut win) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
            .map(|data| data.get::<&mut WindowData>().unwrap())
        else {
            return;
        };

        win.attrs.transient_for = Some(parent);
    }

    pub(crate) fn activate_window(&mut self, window: x::Window) {
        let Some(activation_state) = self.activation_state.as_ref() else {
            return;
        };

        let Some(last_focused_toplevel) = self.last_focused_toplevel else {
            warn!("No last focused toplevel, cannot focus window {window:?}");
            return;
        };

        let Some(data) = self
            .windows
            .get(&last_focused_toplevel)
            .copied()
            .and_then(|id| self.world.entity(id).ok())
        else {
            warn!("Unknown last focused toplevel, cannot focus window {window:?}");
            return;
        };

        let Some(surface) = data.get::<&client::wl_surface::WlSurface>() else {
            warn!("Last focused toplevel has no surface, cannot focus window {window:?}");
            return;
        };
        activation_state.request_token_with_data(
            &self.qh,
            clientside::ActivationData::new(
                window,
                smithay_client_toolkit::activation::RequestData {
                    app_id: data.get::<&WindowData>().unwrap().attrs.class.clone(),
                    seat_and_serial: self.last_kb_serial.clone(),
                    surface: Some((*surface).clone()),
                },
            ),
        );
    }

    pub(crate) fn move_window(&mut self, window: x::Window) {
        let Some(data) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|e| self.world.entity(e).ok())
        else {
            warn!("Requested move of unknown window {window:?}");
            return;
        };

        let Some(last_click_data) = data.get::<&LastClickSerial>() else {
            warn!("Requested move of window {window:?} but we don't have a click serial for it");
            return;
        };

        let role = data.get::<&SurfaceRole>();
        let Some(SurfaceRole::Toplevel(Some(data))) = role.as_deref() else {
            warn!("Requested move of non toplevel {window:?} ({role:?})");
            return;
        };

        data.toplevel._move(&last_click_data.0, last_click_data.1);
    }

    pub(crate) fn resize_window(&mut self, window: x::Window, direction: MoveResizeDirection) {
        let Some(data) = self
            .windows
            .get(&window)
            .copied()
            .and_then(|e| self.world.entity(e).ok())
        else {
            warn!("Requested resize of unknown window {window:?}");
            return;
        };

        let Some(last_click_data) = data.get::<&LastClickSerial>() else {
            warn!("Requested resize of window {window:?} but we don't have a click serial for it");
            return;
        };

        let role = data.get::<&SurfaceRole>();
        let Some(SurfaceRole::Toplevel(Some(data))) = role.as_deref() else {
            warn!("Requested resize of non toplevel {window:?} ({role:?})");
            return;
        };

        let edge = match direction {
            MoveResizeDirection::SizeTopLeft => xdg_toplevel::ResizeEdge::TopLeft,
            MoveResizeDirection::SizeTop => xdg_toplevel::ResizeEdge::Top,
            MoveResizeDirection::SizeTopRight => xdg_toplevel::ResizeEdge::TopRight,
            MoveResizeDirection::SizeRight => xdg_toplevel::ResizeEdge::Right,
            MoveResizeDirection::SizeBottomRight => xdg_toplevel::ResizeEdge::BottomRight,
            MoveResizeDirection::SizeBottom => xdg_toplevel::ResizeEdge::Bottom,
            MoveResizeDirection::SizeBottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
            MoveResizeDirection::SizeLeft => xdg_toplevel::ResizeEdge::Left,
            MoveResizeDirection::MoveKeyboard
            | MoveResizeDirection::SizeKeyboard
            | MoveResizeDirection::Move
            | MoveResizeDirection::Cancel => unreachable!(),
        };

        data.toplevel
            .resize(&last_click_data.0, last_click_data.1, edge);
    }

    pub(crate) fn destroy_window(&mut self, window: x::Window) {
        if let Some(id) = self.windows.remove(&window) {
            self.world.remove::<(x::Window, WindowData)>(id).unwrap();
            if self.world.entity(id).unwrap().is_empty() {
                self.world.despawn(id).unwrap();
            }
        }
    }

    pub(crate) fn new_global_scale(&mut self) -> Option<f64> {
        self.new_scale.take()
    }

    fn handle_activations(&mut self) {
        let Some(activation_state) = self.activation_state.as_ref() else {
            return;
        };

        self.world.pending_activations.retain(|(window, token)| {
            if let Some(surface) = self.windows.get(window).copied().and_then(|id| {
                self.world
                    .world
                    .get::<&client::wl_surface::WlSurface>(id)
                    .ok()
            }) {
                activation_state.activate::<Self>(&surface, token.clone());
                return false;
            }
            true
        });
    }

    fn calc_global_output_offset(&mut self) {
        self.global_output_offset.x = GlobalOutputOffsetDimension::default();
        self.global_output_offset.y = GlobalOutputOffsetDimension::default();
        let mut min_x = None;
        let mut min_y = None;
        for (entity, dimensions) in self.world.query_mut::<&OutputDimensions>() {
            if min_x.is_none_or(|(val, _)| dimensions.x < val) {
                min_x = Some((dimensions.x, entity));
            }
            if min_y.is_none_or(|(val, _)| dimensions.y < val) {
                min_y = Some((dimensions.y, entity));
            }
        }
        if let Some((val, entity)) = min_x {
            self.global_output_offset.x = GlobalOutputOffsetDimension {
                owner: Some(entity),
                value: val,
            };
        }
        if let Some((val, entity)) = min_y {
            self.global_output_offset.y = GlobalOutputOffsetDimension {
                owner: Some(entity),
                value: val,
            };
        }
    }

    /// Creates the appropriate xdg role (toplevel or popup) for the given window.
    /// Returns `true` if the created window is a toplevel.
    fn create_role_window(&mut self, window: x::Window, entity: Entity) -> bool {
        let xdg_surface;
        let mut popup_for = None;
        let mut fullscreen = false;
        let splash;

        {
            let data = self.world.entity(entity).unwrap();
            let surface = data.get::<&client::wl_surface::WlSurface>().unwrap();
            surface.attach(None, 0, 0);
            surface.commit();

            xdg_surface = self.xdg_wm_base.get_xdg_surface(&surface, &self.qh, entity);

            let window_data = data.get::<&WindowData>().unwrap();
            if window_data.attrs.role.is_popup() {
                popup_for = self.last_hovered.or(self.last_focused_toplevel);
                if popup_for.is_none() {
                    warn!(
                        "window for {:?} marked popup but no parent; making toplevel",
                        surface.id()
                    );
                }
            }
            splash = window_data.attrs.role == WindowRole::Splash;

            let (width, height) = (window_data.attrs.dims.width, window_data.attrs.dims.height);
            for (_, dimensions) in self.world.query::<&OutputDimensions>().iter() {
                if dimensions.width == width as i32 && dimensions.height == height as i32 {
                    fullscreen = true;
                    popup_for = None;
                    break;
                }
            }
            if window_data.attrs.fullscreen {
                fullscreen = true;
                popup_for = None;
            }
        }

        let (role, is_toplevel) = if let Some(parent) = popup_for {
            let data = self.create_popup(entity, xdg_surface, parent);
            (SurfaceRole::Popup(Some(data)), false)
        } else {
            let data = self.create_toplevel(entity, xdg_surface, fullscreen, splash);
            (SurfaceRole::Toplevel(Some(data)), true)
        };

        let (surface_role, client) = self
            .world
            .query_one_mut::<(Option<&SurfaceRole>, &client::wl_surface::WlSurface)>(entity)
            .unwrap();

        let new_role_type = std::mem::discriminant(&role);
        if let Some(role) = surface_role {
            let old_role_type = std::mem::discriminant(role);
            assert_eq!(
                new_role_type, old_role_type,
                "Surface for {window:?} already had a role: {role:?}"
            );
        }

        client.commit();
        self.world.insert(entity, (role,)).unwrap();

        is_toplevel
    }

    fn create_toplevel(
        &mut self,
        entity: Entity,
        xdg: XdgSurface,
        fullscreen: bool,
        splash: bool,
    ) -> ToplevelData {
        let window = self.world.get::<&WindowData>(entity).unwrap();
        debug!(
            "creating toplevel for {:?} fullscreen: {fullscreen:?}",
            *self.world.get::<&x::Window>(entity).unwrap()
        );

        let toplevel = xdg.get_toplevel(&self.qh, entity);
        let size_hints = window.attrs.size_hints;
        let dims = window.attrs.dims;

        let group = window.attrs.group.and_then(|win| {
            let id = self.windows.get(&win).copied()?;
            Some(self.world.get::<&WindowData>(id).unwrap())
        });
        if let Some(class) = window
            .attrs
            .class
            .as_ref()
            .or(group.as_ref().and_then(|g| g.attrs.class.as_ref()))
        {
            toplevel.set_app_id(class.to_string());
        }
        if let Some(title) = window
            .attrs
            .title
            .as_ref()
            .or(group.as_ref().and_then(|g| g.attrs.title.as_ref()))
        {
            toplevel.set_title(title.name().to_string());
        }

        if fullscreen {
            toplevel.set_fullscreen(None);
        }

        let wl_decoration = self.decoration_manager.as_ref().map(|decoration_manager| {
            let decoration =
                decoration_manager.get_toplevel_decoration(&toplevel, &self.qh, entity);
            decoration.set_mode(
                window
                    .attrs
                    .decorations
                    .map_or(zxdg_toplevel_decoration_v1::Mode::ServerSide, From::from),
            );
            decoration
        });

        // X11 side wants server side decorations, but compositor won't provide them
        // so we provide our own

        let surface = self
            .world
            .get::<&client::wl_surface::WlSurface>(entity)
            .unwrap();
        let needs_satellite_decorations =
            wl_decoration.is_none() && window.attrs.decorations.is_none_or(|d| d.is_serverside());
        let (sat_decoration, buf) = needs_satellite_decorations
            .then(|| {
                DecorationsDataSatellite::try_new(
                    self,
                    &surface,
                    window.attrs.title.as_ref().map(WmName::name),
                )
            })
            .flatten()
            .unzip();

        if let (Some(activation_state), Some(token)) = (
            self.activation_state.as_ref(),
            window.activation_token.clone(),
        ) {
            activation_state.activate::<Self>(&surface, token);
        }

        if let Some(parent) = window.attrs.transient_for {
            // TODO: handle transient_for window not being mapped/not a toplevel
            'b: {
                let Some(parent_id) = self.windows.get(&parent).copied() else {
                    warn!(
                        "Window {:?} is marked transient for unknown window {:?}",
                        *self.world.get::<&x::Window>(entity).unwrap(),
                        parent
                    );
                    break 'b;
                };

                let role = self.world.get::<&SurfaceRole>(parent_id);
                let Ok(SurfaceRole::Toplevel(Some(parent_toplevel))) = role.as_deref() else {
                    warn!("Window {parent:?} was not an active toplevel, not setting as parent");
                    break 'b;
                };

                toplevel.set_parent(Some(&parent_toplevel.toplevel));
            }
        }

        drop(window);
        drop(group);
        drop(surface);
        if let Some(mut b) = buf.flatten() {
            b.run_on(&mut self.world);
        }

        let data = ToplevelData {
            xdg: XdgSurfaceData {
                surface: xdg,
                configured: false,
                pending: None,
            },
            toplevel,
            fullscreen: false,
            maximized: false,
            constrained_size: None,
            decoration: DecorationsData {
                wl: wl_decoration,
                satellite: sat_decoration,
            },
        };

        // Application splash windows are usually startup displays, so reporting their dimensions
        // as fixed has no downside. The upside is tiling Wayland compositors use fixed size as a
        // heurisitc to display those windows on a seperate floating level.
        // https://yalter.github.io/niri/Floating-Windows.html
        let size_hints = if splash {
            let size = WinSize {
                width: dims.width.into(),
                height: dims.height.into(),
            };
            Some(WmNormalHints {
                min_size: Some(size),
                max_size: Some(size),
            })
        } else {
            size_hints
        };
        if let Some(hints) = &size_hints {
            let scale = self.world.get::<&SurfaceScaleFactor>(entity).unwrap().0;
            event::update_size_hints(&data, hints, scale);
        }

        data
    }

    fn popup_parent_geometry(&self, parent: x::Window) -> Option<PopupParentGeometry> {
        let id = *self.windows.get(&parent)?;
        let dims = self.world.get::<&WindowData>(id).ok()?.attrs.dims;
        let role = self.world.get::<&SurfaceRole>(id).ok()?;
        Some(PopupParentGeometry::new(dims, &role))
    }

    fn create_popup(&mut self, entity: Entity, xdg: XdgSurface, parent: x::Window) -> PopupData {
        let (window_dims, initial_scale, parent_geometry, parent_surface, x_window) = {
            let mut query = self
                .world
                .query_one::<(&mut WindowData, &mut SurfaceScaleFactor, &x::Window)>(entity)
                .unwrap();
            let (window, scale, x_window) = query.get().unwrap();

            let mut parent_query = self
                .world
                .query_one::<(&WindowData, &SurfaceScaleFactor, &SurfaceRole)>(
                    self.windows[&parent],
                )
                .unwrap();
            let (parent_window, parent_scale, parent_role) = parent_query.get().unwrap();

            let parent_offset = parent_window.output_offset;
            window.output_offset = parent_offset;
            *scale = *parent_scale;

            (
                window.attrs.dims,
                parent_scale.0,
                PopupParentGeometry::new(parent_window.attrs.dims, parent_role),
                parent_role.xdg().unwrap().surface.clone(),
                *x_window,
            )
        };

        debug!(
            "creating popup ({:?}) {:?} {:?} {:?} {entity:?} (scale: {initial_scale})",
            x_window,
            parent,
            window_dims,
            xdg.id()
        );

        let positioner = self.xdg_wm_base.create_positioner(&self.qh, ());
        parent_geometry.position(&positioner, window_dims, initial_scale);
        positioner.set_anchor(Anchor::TopLeft);
        positioner.set_gravity(Gravity::BottomRight);
        positioner
            .set_constraint_adjustment(ConstraintAdjustment::SlideX | ConstraintAdjustment::SlideY);
        let popup = xdg.get_popup(Some(&parent_surface), &positioner, &self.qh, entity);

        PopupData {
            popup,
            positioner,
            xdg: XdgSurfaceData {
                surface: xdg,
                configured: false,
                pending: None,
            },
            parent,
        }
    }
}

#[derive(Default, Debug, Copy, Clone)]
pub struct PendingSurfaceState {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

struct PendingWindowConfigure;

impl From<WindowDims> for PendingSurfaceState {
    fn from(dims: WindowDims) -> Self {
        Self {
            x: i32::from(dims.x),
            y: i32::from(dims.y),
            width: i32::from(dims.width),
            height: i32::from(dims.height),
        }
    }
}
