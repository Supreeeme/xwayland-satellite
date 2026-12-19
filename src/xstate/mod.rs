mod cursor_theme;
mod settings;
use settings::Settings;
mod selection;
use selection::{Selection, SelectionState};
#[cfg(test)]
mod tests;
mod xresources;

use crate::XConnection;
use bitflags::bitflags;
use log::{debug, trace, warn};
use std::collections::HashMap;
use std::os::fd::BorrowedFd;
use std::rc::Rc;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1;
use xcb::{Xid, XidNew, x};
use xcb_util_cursor::{Cursor, CursorContext};

// Sometimes we'll get events on windows that have already been destroyed
#[derive(Debug)]
enum MaybeBadWindow {
    BadWindow,
    Other(xcb::Error),
}
impl From<xcb::Error> for MaybeBadWindow {
    fn from(value: xcb::Error) -> Self {
        match value {
            xcb::Error::Protocol(xcb::ProtocolError::X(
                x::Error::Window(_) | x::Error::Drawable(_),
                _,
            )) => Self::BadWindow,
            other => Self::Other(other),
        }
    }
}
impl From<xcb::ProtocolError> for MaybeBadWindow {
    fn from(value: xcb::ProtocolError) -> Self {
        match value {
            xcb::ProtocolError::X(x::Error::Window(_) | x::Error::Drawable(_), _) => {
                Self::BadWindow
            }
            other => Self::Other(xcb::Error::Protocol(other)),
        }
    }
}

type XResult<T> = Result<T, MaybeBadWindow>;
macro_rules! unwrap_or_skip_bad_window {
    ($err:expr, $skip:expr) => {
        match $err {
            Ok(v) => v,
            Err(e) => {
                let err = MaybeBadWindow::from(e);
                match err {
                    MaybeBadWindow::BadWindow => $skip,
                    MaybeBadWindow::Other(other) => panic!("X11 protocol error: {other:?}"),
                }
            }
        }
    };
}
macro_rules! unwrap_or_skip_bad_window_ret {
    ($err:expr) => {
        unwrap_or_skip_bad_window!($err, return)
    };
}

struct PropertyCookieWrapper<'a> {
    connection: &'a xcb::Connection,
    cookie: x::GetPropertyCookie,
}
impl PropertyCookieWrapper<'_> {
    fn new(
        connection: &'_ xcb::Connection,
        cookie: x::GetPropertyCookie,
    ) -> PropertyCookieWrapper<'_> {
        PropertyCookieWrapper { connection, cookie }
    }
    /// Get the result from our property cookie.
    fn resolve<F>(self, f: impl FnOnce(x::GetPropertyReply) -> Option<F>) -> XResult<Option<F>> {
        let reply = self.connection.wait_for_reply(self.cookie)?;
        if reply.r#type() == x::ATOM_NONE {
            Ok(None)
        } else {
            Ok(f(reply))
        }
    }
}

#[derive(Debug)]
pub enum WmName {
    WmName(String),
    NetWmName(String),
}

impl WmName {
    pub fn name(&self) -> &str {
        match self {
            Self::WmName(n) => n,
            Self::NetWmName(n) => n,
        }
    }
}

pub struct XState {
    connection: Rc<xcb::Connection>,
    atoms: Atoms,
    window_atoms: WindowTypes,
    root: x::Window,
    wm_window: x::Window,
    selection_state: SelectionState,
    settings: Settings,
    max_req_bytes: usize,
    /// Cursor names already looked up, by atom.
    cursor_names: HashMap<u32, String>,
    /// Name of the cursor displayed at startup, handed to the server on the
    /// first event pass (XFixes only reports later changes).
    initial_cursor_name: Option<Option<String>>,
    /// Theme cursor images by hash. Reading the themes takes a noticeable
    /// moment, so it is built on a background thread started at startup;
    /// unnamed cursors keep their image until it is ready.
    cursor_image_index: std::sync::Arc<std::sync::OnceLock<cursor_theme::CursorImageIndex>>,
    /// Names recognized from the images of unnamed cursors, by XFixes serial.
    recognized_cursors: HashMap<u32, Option<&'static str>>,
}

impl XState {
    pub fn new(fd: BorrowedFd) -> Self {
        let connection = Rc::new(
            xcb::Connection::connect_with_fd_and_extensions(
                BorrowedFd::try_clone_to_owned(&fd).unwrap(),
                None,
                &[
                    xcb::Extension::Composite,
                    xcb::Extension::RandR,
                    xcb::Extension::XFixes,
                    xcb::Extension::Res,
                ],
                &[],
            )
            .unwrap(),
        );
        let setup = connection.get_setup();
        let screen = setup.roots().next().unwrap();
        let root = screen.root();

        connection
            .send_and_check_request(&x::ChangeWindowAttributes {
                window: root,
                value_list: &[x::Cw::EventMask(
                    x::EventMask::SUBSTRUCTURE_REDIRECT // To have Xwayland send us WL_SURFACE_ID
                    | x::EventMask::SUBSTRUCTURE_NOTIFY // To get notified whenever new windows are created
                    | x::EventMask::RESIZE_REDIRECT,
                )],
            })
            .unwrap();

        let atoms = Atoms::intern_all(&connection).unwrap();
        trace!("atoms: {atoms:#?}");

        // This makes Xwayland spit out damage tracking
        connection
            .send_and_check_request(&xcb::composite::RedirectSubwindows {
                window: screen.root(),
                update: xcb::composite::Redirect::Manual,
            })
            .unwrap();

        // Track RandR output changes
        connection
            .send_and_check_request(&xcb::randr::SelectInput {
                window: root,
                enable: xcb::randr::NotifyMask::RESOURCE_CHANGE,
            })
            .unwrap();

        // negotiate xfixes version (2 for cursor names)
        let reply = connection
            .wait_for_reply(connection.send_request(&xcb::xfixes::QueryVersion {
                client_major_version: 2,
                client_minor_version: 0,
            }))
            .unwrap();
        log::info!(
            "xfixes version: {}.{}",
            reply.major_version(),
            reply.minor_version()
        );
        use xcb::xfixes::SelectionEventMask;
        connection
            .send_and_check_request(&xcb::xfixes::SelectSelectionInput {
                window: root,
                selection: atoms.clipboard,
                event_mask: SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            })
            .unwrap();
        connection
            .send_and_check_request(&xcb::xfixes::SelectSelectionInput {
                window: root,
                selection: atoms.xsettings,
                event_mask: SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            })
            .unwrap();
        connection
            .send_and_check_request(&xcb::xfixes::SelectSelectionInput {
                window: root,
                selection: atoms.primary,
                event_mask: SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            })
            .unwrap();
        let mut initial_cursor_name = None;
        {
            // Setup default cursor theme
            let ctx = CursorContext::new(&connection, screen).unwrap();
            let left_ptr = ctx.load_cursor(Cursor::LeftPtr);
            connection
                .send_and_check_request(&x::ChangeWindowAttributes {
                    window: root,
                    value_list: &[x::Cw::Cursor(left_ptr)],
                })
                .unwrap();
            // xcb-cursor does not name what it loads (libXcursor does); name it
            // so it can be forwarded as a cursor shape like any themed cursor.
            if reply.major_version() >= 2 {
                connection.send_request(&xcb::xfixes::SetCursorName {
                    cursor: left_ptr,
                    name: b"left_ptr",
                });
                // Report the name of the displayed cursor whenever it changes.
                connection
                    .send_and_check_request(&xcb::xfixes::SelectCursorInput {
                        window: root,
                        event_mask: xcb::xfixes::CursorNotifyMask::DISPLAY_CURSOR,
                    })
                    .unwrap();
                initial_cursor_name = connection
                    .wait_for_reply(connection.send_request(&xcb::xfixes::GetCursorImageAndName {}))
                    .ok()
                    .map(|reply| reply.name().to_utf8().into_owned())
                    .map(|name| (!name.is_empty()).then_some(name));
            }
        }

        let wm_window = connection.generate_id();
        let selection_state = SelectionState::new(&connection, root, &atoms);
        let window_atoms = WindowTypes::intern_all(&connection).unwrap();
        let settings = Settings::new(&connection, &atoms, root);
        // maximum-request-length is returned in units of 4 bytes.
        // Additionally, requests use 32 bytes of metadata which cannot store arbitrary data
        let max_req_bytes = (connection.get_maximum_request_length() * 4 - 32) as usize;

        let mut r = Self {
            connection,
            wm_window,
            root,
            atoms,
            window_atoms,
            selection_state,
            settings,
            max_req_bytes,
            cursor_names: HashMap::new(),
            initial_cursor_name,
            cursor_image_index: Default::default(),
            recognized_cursors: HashMap::new(),
        };
        r.start_cursor_image_index();
        r.create_ewmh_window();
        r.set_xsettings_owner();
        r
    }

    pub(super) fn set_max_req_bytes(&mut self, max_req_bytes: usize) {
        // `max_req_bytes` is initialized to the largest possible value before transfer problems
        // would begin to occur. This function is called once during initialization only in
        // integration tests, so this overly simple check is fine.
        assert!(self.max_req_bytes >= max_req_bytes);
        self.max_req_bytes = max_req_bytes;
    }

    pub fn server_state_setup(
        &self,
        server_state: super::EarlyServerState,
    ) -> super::RealServerState {
        let mut c = RealConnection::new(self.connection.clone(), self.atoms.clone());
        c.update_outputs(self.root);
        server_state.upgrade_connection(c)
    }

    fn set_root_property<P: x::PropEl>(&self, property: x::Atom, r#type: x::Atom, data: &[P]) {
        self.connection
            .send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: self.root,
                property,
                r#type,
                data,
            })
            .unwrap();
    }

    fn create_ewmh_window(&mut self) {
        self.connection
            .send_and_check_request(&x::CreateWindow {
                depth: 0,
                wid: self.wm_window,
                parent: self.root,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                border_width: 0,
                class: x::WindowClass::InputOnly,
                visual: x::COPY_FROM_PARENT,
                value_list: &[],
            })
            .unwrap();

        self.set_root_property(self.atoms.wm_check, x::ATOM_WINDOW, &[self.wm_window]);
        self.set_root_property(self.atoms.active_win, x::ATOM_WINDOW, &[x::Window::none()]);
        self.set_root_property(
            self.atoms.supported,
            x::ATOM_ATOM,
            &[
                self.atoms.active_win,
                self.atoms.motif_wm_hints,
                self.atoms.net_wm_state,
                self.atoms.wm_fullscreen,
                self.atoms.moveresize,
            ],
        );

        self.connection
            .send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: self.wm_window,
                property: self.atoms.wm_check,
                r#type: x::ATOM_WINDOW,
                data: &[self.wm_window],
            })
            .unwrap();

        self.connection
            .send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: self.wm_window,
                property: self.atoms.net_wm_name,
                r#type: x::ATOM_STRING,
                data: b"xwayland-satellite",
            })
            .unwrap();

        self.connection
            .send_and_check_request(&x::SetSelectionOwner {
                owner: self.wm_window,
                selection: self.atoms.wm_s0,
                time: x::CURRENT_TIME,
            })
            .unwrap();

        self.connection
            .send_and_check_request(&x::SetSelectionOwner {
                owner: self.wm_window,
                selection: self.atoms.net_wm_cm_s0,
                time: x::CURRENT_TIME,
            })
            .unwrap();
    }

    pub fn handle_events(&mut self, server_state: &mut super::RealServerState) -> bool {
        macro_rules! unwrap_or_skip_bad_window_cont {
            ($err:expr) => {
                unwrap_or_skip_bad_window!($err, continue)
            };
        }

        let mut handled = false;

        if let Some(name) = self.initial_cursor_name.take() {
            server_state.set_x_cursor_name(name.as_deref());
        }

        let mut ignored_windows = Vec::new();
        while let Some(event) = self.connection.poll_for_event().unwrap() {
            handled = true;
            trace!("x11 event: {event:?}");

            if self.handle_selection_event(&event, server_state) {
                continue;
            }

            match event {
                xcb::Event::X(x::Event::CreateNotify(e)) => {
                    debug!("new window: {e:?}");
                    server_state.new_window(
                        e.window(),
                        e.override_redirect(),
                        (&e).into(),
                        self.get_pid(e.window()),
                    );
                }
                xcb::Event::X(x::Event::ReparentNotify(e)) => {
                    debug!("reparent event: {e:?}");
                    if e.parent() == self.root {
                        let geometry = self.connection.send_request(&x::GetGeometry {
                            drawable: x::Drawable::Window(e.window()),
                        });
                        let attrs = self
                            .connection
                            .send_request(&x::GetWindowAttributes { window: e.window() });
                        let geometry = unwrap_or_skip_bad_window_cont!(
                            self.connection.wait_for_reply(geometry)
                        );
                        let attrs =
                            unwrap_or_skip_bad_window_cont!(self.connection.wait_for_reply(attrs));

                        server_state.new_window(
                            e.window(),
                            attrs.override_redirect(),
                            WindowDims {
                                x: geometry.x(),
                                y: geometry.y(),
                                width: geometry.width(),
                                height: geometry.height(),
                            },
                            self.get_pid(e.window()),
                        );
                    } else {
                        debug!("destroying window since its parent is no longer root!");
                        server_state.destroy_window(e.window());
                        ignored_windows.push(e.window());
                    }
                }
                xcb::Event::X(x::Event::MapRequest(e)) => {
                    debug!("requested to map {:?}", e.window());
                    unwrap_or_skip_bad_window_cont!(self.connection.send_and_check_request(
                        &x::ConfigureWindow {
                            window: e.window(),
                            value_list: &[x::ConfigWindow::StackMode(x::StackMode::Below)]
                        }
                    ));
                    unwrap_or_skip_bad_window_cont!(
                        self.connection
                            .send_and_check_request(&x::MapWindow { window: e.window() })
                    );
                }
                xcb::Event::X(x::Event::MapNotify(e)) => {
                    unwrap_or_skip_bad_window_cont!(self.connection.send_and_check_request(
                        &x::ChangeWindowAttributes {
                            window: e.window(),
                            value_list: &[x::Cw::EventMask(x::EventMask::PROPERTY_CHANGE)],
                        }
                    ));
                    unwrap_or_skip_bad_window_cont!(
                        self.handle_window_properties(server_state, e.window())
                    );
                    server_state.map_window(e.window());
                    unwrap_or_skip_bad_window_cont!(self.connection.send_and_check_request(
                        &x::ChangeProperty {
                            mode: x::PropMode::Replace,
                            window: e.window(),
                            property: self.atoms.wm_state,
                            r#type: self.atoms.wm_state,
                            data: &[WmState::Normal as u32, x::Window::none().resource_id()],
                        }
                    ));
                }
                xcb::Event::X(x::Event::ConfigureNotify(e)) => {
                    server_state.reconfigure_window(e);
                }
                xcb::Event::X(x::Event::UnmapNotify(e)) => {
                    if e.window() == self.root {
                        warn!("ignoring UnmapNotify for the root window");
                        continue;
                    }

                    trace!("unmap event: {:?}", e.event());
                    server_state.unmap_window(e.window());
                    let active_win = self
                        .connection
                        .wait_for_reply(self.get_property_cookie(
                            self.root,
                            self.atoms.active_win,
                            x::ATOM_WINDOW,
                            1,
                        ))
                        .unwrap();

                    let active_win: &[x::Window] = active_win.value();
                    if active_win[0] == e.window() {
                        let restore_to = server_state.focus_restore_target();
                        server_state.connection.focus_window(restore_to, None);
                    }

                    unwrap_or_skip_bad_window_cont!(self.connection.send_and_check_request(
                        &x::ChangeWindowAttributes {
                            window: e.window(),
                            value_list: &[x::Cw::EventMask(x::EventMask::empty())],
                        }
                    ));

                    unwrap_or_skip_bad_window_cont!(self.connection.send_and_check_request(
                        &x::ChangeProperty {
                            mode: x::PropMode::Replace,
                            window: e.window(),
                            property: self.atoms.wm_state,
                            r#type: self.atoms.wm_state,
                            data: &[WmState::Withdrawn as u32, x::Window::none().resource_id()],
                        }
                    ));
                }
                xcb::Event::X(x::Event::DestroyNotify(e)) => {
                    debug!("destroying window {:?}", e.window());
                    server_state.destroy_window(e.window());
                }
                xcb::Event::X(x::Event::PropertyNotify(e)) => {
                    if ignored_windows.contains(&e.window()) {
                        continue;
                    }
                    self.handle_property_change(e, server_state);
                }
                xcb::Event::X(x::Event::ConfigureRequest(e)) => {
                    debug!("{:?} request: {:?}", e.window(), e.value_mask());

                    let mut list = Vec::new();
                    let mask = e.value_mask();

                    if server_state.can_change_position(e.window()) {
                        if mask.contains(x::ConfigWindowMask::X) {
                            list.push(x::ConfigWindow::X(e.x().into()));
                        }
                        if mask.contains(x::ConfigWindowMask::Y) {
                            list.push(x::ConfigWindow::Y(e.y().into()));
                        }
                    }
                    if mask.contains(x::ConfigWindowMask::WIDTH) {
                        list.push(x::ConfigWindow::Width(e.width().into()));
                    }
                    if mask.contains(x::ConfigWindowMask::HEIGHT) {
                        list.push(x::ConfigWindow::Height(e.height().into()));
                    }

                    unwrap_or_skip_bad_window_cont!(self.connection.send_and_check_request(
                        &x::ConfigureWindow {
                            window: e.window(),
                            value_list: &list,
                        }
                    ));
                }
                xcb::Event::X(x::Event::ClientMessage(e)) => {
                    self.handle_client_message(e, server_state);
                }
                xcb::Event::X(x::Event::MappingNotify(_)) => {}
                xcb::Event::XFixes(xcb::xfixes::Event::CursorNotify(e)) => {
                    let name = match self.cursor_name(e.name()) {
                        Some(name) => Some(name),
                        None => self.recognize_cursor(e.cursor_serial()).map(str::to_owned),
                    };
                    server_state.set_x_cursor_name(name.as_deref());
                }
                xcb::Event::RandR(xcb::randr::Event::Notify(e))
                    if matches!(e.u(), xcb::randr::NotifyData::Rc(_)) =>
                {
                    server_state.connection.update_outputs(self.root);
                }
                other => {
                    warn!("unhandled event: {other:?}");
                }
            }

            server_state.run();
        }
        handled
    }

    /// The XFixes name of a cursor, `None` for an unnamed one.
    fn cursor_name(&mut self, atom: x::Atom) -> Option<String> {
        if atom == x::ATOM_NONE {
            return None;
        }
        let connection = &self.connection;
        Some(
            self.cursor_names
                .entry(atom.resource_id())
                .or_insert_with(|| get_atom_name(connection, atom))
                .clone(),
        )
    }

    /// Name an unnamed cursor by matching its image against the cursor themes
    /// (see `cursor_theme`).
    fn recognize_cursor(&mut self, serial: u32) -> Option<&'static str> {
        /// Bound on remembered cursors; animated cursors create new ones.
        const MAX_RECOGNIZED: usize = 4096;

        if let Some(name) = self.recognized_cursors.get(&serial) {
            return *name;
        }
        // Not ready yet: keep the image, and try again when this cursor is
        // displayed next.
        let index = self.cursor_image_index.clone();
        let index = index.get()?;
        let reply = self
            .connection
            .wait_for_reply(
                self.connection
                    .send_request(&xcb::xfixes::GetCursorImage {}),
            )
            .ok()?;
        // The cursor may have changed again since the event was sent; a later
        // event covers the new one.
        if reply.cursor_serial() != serial {
            return None;
        }
        let hash = cursor_theme::image_hash(
            reply.width().into(),
            reply.height().into(),
            reply.cursor_image(),
        );
        let name = index.lookup(hash);
        debug!("unnamed cursor {serial} recognized as {name:?}");
        if self.recognized_cursors.len() >= MAX_RECOGNIZED {
            self.recognized_cursors.clear();
        }
        self.recognized_cursors.insert(serial, name);
        name
    }

    fn start_cursor_image_index(&self) {
        let themes = cursor_theme::candidate_themes(&self.resource_manager_string());
        let index = self.cursor_image_index.clone();
        let spawned = std::thread::Builder::new()
            .name("cursor-theme-index".into())
            .spawn(move || {
                let search_path = cursor_theme::search_path();
                let built = cursor_theme::CursorImageIndex::build(
                    &themes,
                    crate::server::cursor_shape::known_x_cursor_names(),
                    &search_path,
                    |a, b| {
                        let shape = crate::server::cursor_shape::shape_for_x_cursor_name;
                        shape(a) == shape(b)
                    },
                );
                let _ = index.set(built);
            });
        if let Err(err) = spawned {
            warn!("could not start the cursor theme index: {err}");
        }
    }

    /// The root window's RESOURCE_MANAGER string (empty if unset).
    fn resource_manager_string(&self) -> String {
        self.connection
            .wait_for_reply(self.connection.send_request(&x::GetProperty {
                delete: false,
                window: self.root,
                property: self.atoms.resource_manager,
                r#type: x::ATOM_STRING,
                long_offset: 0,
                long_length: u32::MAX,
            }))
            .ok()
            .filter(|reply| reply.r#type() == x::ATOM_STRING)
            .map(|reply| String::from_utf8_lossy(reply.value::<u8>()).into_owned())
            .unwrap_or_default()
    }

    fn handle_client_message(
        &self,
        e: x::ClientMessageEvent,
        server_state: &mut super::RealServerState,
    ) {
        match e.r#type() {
            x if x == self.atoms.wl_surface_id => {
                panic!(concat!(
                    "Xserver should be using WL_SURFACE_SERIAL, not WL_SURFACE_ID\n",
                    "Your Xwayland is likely too old, it should be version 23.1 or greater."
                ));
            }
            x if x == self.atoms.wl_surface_serial => {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    unreachable!();
                };
                server_state.set_window_serial(e.window(), [data[0], data[1]]);
            }
            x if x == self.atoms.net_wm_state => {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    unreachable!();
                };
                let Ok(action) = SetState::try_from(data[0]) else {
                    warn!("unknown action for _NET_WM_STATE: {}", data[0]);
                    return;
                };
                let prop1 = x::Atom::new(data[1]);
                let prop2 = x::Atom::new(data[2]);

                trace!("_NET_WM_STATE ({action:?}) props: {prop1:?} {prop2:?}");

                for prop in [prop1, prop2] {
                    match prop {
                        x if x == self.atoms.wm_fullscreen => {
                            server_state.set_fullscreen(e.window(), action);
                        }
                        _ => {}
                    }
                }
            }
            x if x == self.atoms.active_win => {
                server_state.activate_window(e.window());
            }
            x if x == self.atoms.moveresize => {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    unreachable!();
                };

                let (_x_root, _y_root) = (data[0], data[1]);
                let Ok(direction) = MoveResizeDirection::try_from(data[2]) else {
                    warn!("unknown direction for _NET_WM_MOVERESIZE: {}", data[2]);
                    return;
                };
                let button = data[3];
                // XXX: This can technically be driven by keyboard events and other mouse buttons as well,
                // but I haven't found an application that does this yet. We'll cross that bridge when we get to it.
                if button != 1 {
                    warn!(
                        "Attempted move/resize of {:?} with non left click button ({button})",
                        e.window()
                    );
                    return;
                }

                match direction {
                    MoveResizeDirection::Move => {
                        server_state.move_window(e.window());
                    }
                    MoveResizeDirection::SizeTopLeft
                    | MoveResizeDirection::SizeTop
                    | MoveResizeDirection::SizeTopRight
                    | MoveResizeDirection::SizeRight
                    | MoveResizeDirection::SizeBottomRight
                    | MoveResizeDirection::SizeBottom
                    | MoveResizeDirection::SizeBottomLeft
                    | MoveResizeDirection::SizeLeft => {
                        server_state.resize_window(e.window(), direction);
                    }
                    MoveResizeDirection::SizeKeyboard
                    | MoveResizeDirection::MoveKeyboard
                    | MoveResizeDirection::Cancel => {
                        warn!(
                            "Unimplemented window move/resize action: {direction:?} ({:?})",
                            e.window()
                        );
                    }
                }
            }
            t => warn!(
                "unrecognized message: {:?}",
                get_atom_name(&self.connection, t)
            ),
        }
    }

    fn handle_window_properties(
        &self,
        server_state: &mut super::RealServerState,
        window: x::Window,
    ) -> XResult<()> {
        let mut title = self.get_net_wm_name(window)?;
        if title.is_none() {
            title = self.get_wm_name(window)?;
        }
        if let Some(name) = title {
            server_state.set_win_title(window, name);
        }

        let wm_class = self.get_wm_class(window)?;
        if let Some(class) = wm_class.clone() {
            server_state.set_win_class(window, class);
        }

        let size_hints = self.get_wm_size_hints(window)?;
        if let Some(hints) = size_hints {
            server_state.set_size_hints(window, hints);
        }

        if let Some(protocols) = self.get_protocols(window)? {
            server_state.set_take_focus(window, protocols.contains(&self.atoms.wm_take_focus));
        }

        let motif_wm_hints = self.get_motif_wm_hints(window)?;
        if let Some(decorations) = motif_wm_hints.as_ref().and_then(|m| m.decorations) {
            server_state.set_win_decorations(window, decorations);
        }

        let wm_hints = self.get_wm_hints(window)?;
        if let Some(hints) = wm_hints {
            server_state.set_win_hints(window, hints);
        }

        let transient_for = self.get_transient_for(window)?;
        let override_redirect = self.get_override_redirect(window)?;
        server_state.set_override_redirect(window, override_redirect);

        let window_types = self
            .get_net_wm_window_types(window)?
            .unwrap_or_else(Vec::new);

        let heuristics = WindowRoleHeuristics {
            override_redirect,
            has_transient_for: transient_for.is_some(),
            window_types,
            motif_wm_hints,
            wm_class,
            wm_normal_hints: size_hints,
        };
        let role = heuristics.guess_window_role(&self.window_atoms);
        if log::log_enabled!(target: "window_role_heuristics", log::Level::Debug) {
            debug!(
                target: "window_role_heuristics",
                "{window:?} set to {role:?} - properties: {}",
                heuristics.log(&self.connection)
            );
        }
        server_state.set_window_role(window, role);
        if let Some(parent) = transient_for.and_then(|t| (!role.is_popup()).then_some(t)) {
            server_state.set_transient_for(window, parent);
        }

        Ok(())
    }

    fn get_property_cookie(
        &self,
        window: x::Window,
        property: x::Atom,
        ty: x::Atom,
        long_length: u32,
    ) -> x::GetPropertyCookie {
        self.connection.send_request(&x::GetProperty {
            delete: false,
            window,
            property,
            r#type: ty,
            long_offset: 0,
            long_length,
        })
    }

    fn get_wm_class(&self, window: x::Window) -> XResult<Option<String>> {
        let cookie = self.get_property_cookie(window, x::ATOM_WM_CLASS, x::ATOM_STRING, 256);
        let resolver = move |reply: x::GetPropertyReply| {
            let data: &[u8] = reply.value();
            trace!("wm class data: {data:?}");
            // wm class (normally) is instance + class - ignore instance
            let mut fields = data.split(|b| *b == 0u8).filter(|s| !s.is_empty());
            let instance = fields.next();
            let class = fields.next().or(instance).unwrap_or(&[]);
            trace!("{window:?} class: {class:?}");
            Some(String::from_utf8_lossy(class).to_string())
        };
        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_wm_name(&self, window: x::Window) -> XResult<Option<WmName>> {
        let cookie = self.get_property_cookie(window, x::ATOM_WM_NAME, x::ATOM_STRING, 256);
        let resolver = |reply: x::GetPropertyReply| {
            let data: &[u8] = reply.value();
            // strip trailing zeros or wayland-rs will lose its mind
            // https://github.com/Smithay/wayland-rs/issues/748
            let data = data.split(|byte| *byte == 0).next().unwrap();
            let name = String::from_utf8_lossy(data).to_string();
            Some(WmName::WmName(name))
        };

        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_net_wm_name(&self, window: x::Window) -> XResult<Option<WmName>> {
        let cookie =
            self.get_property_cookie(window, self.atoms.net_wm_name, self.atoms.utf8_string, 256);
        let resolver = |reply: x::GetPropertyReply| {
            let data: &[u8] = reply.value();
            let data = data.split(|byte| *byte == 0).next().unwrap();
            let name = String::from_utf8_lossy(data).to_string();
            Some(WmName::NetWmName(name))
        };

        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_wm_hints(&self, window: x::Window) -> XResult<Option<WmHints>> {
        let cookie = self.get_property_cookie(window, x::ATOM_WM_HINTS, x::ATOM_WM_HINTS, 9);
        let resolver = |reply: x::GetPropertyReply| {
            let data: [u32; 9] = reply.value().try_into().ok()?;
            let hints = WmHints::from(data);
            trace!("wm hints: {hints:?}");
            Some(hints)
        };
        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_protocols(&self, window: x::Window) -> XResult<Option<Vec<x::Atom>>> {
        let cookie = self.get_property_cookie(window, self.atoms.wm_protocols, x::ATOM_ATOM, 10);
        let resolver = |reply: x::GetPropertyReply| Some(reply.value::<x::Atom>().to_vec());
        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_wm_size_hints(&self, window: x::Window) -> XResult<Option<WmNormalHints>> {
        let cookie =
            self.get_property_cookie(window, x::ATOM_WM_NORMAL_HINTS, x::ATOM_WM_SIZE_HINTS, 18);
        let resolver = |reply: x::GetPropertyReply| {
            let data: [u32; 18] = reply.value().try_into().ok()?;
            Some(WmNormalHints::from(data))
        };

        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_motif_wm_hints(&self, window: x::Window) -> XResult<Option<motif::Hints>> {
        let cookie = self.get_property_cookie(
            window,
            self.atoms.motif_wm_hints,
            self.atoms.motif_wm_hints,
            5,
        );
        let resolver = |reply: x::GetPropertyReply| {
            let data: [u32; 5] = reply.value().try_into().ok()?;
            Some(motif::Hints::from(data))
        };

        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_transient_for(&self, window: x::Window) -> XResult<Option<x::Window>> {
        let cookie =
            self.get_property_cookie(window, self.atoms.wm_transient_for, x::ATOM_WINDOW, 1);
        let resolver = |reply: x::GetPropertyReply| reply.value::<x::Window>().first().copied();
        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_net_wm_window_types(&self, window: x::Window) -> XResult<Option<Vec<x::Atom>>> {
        let cookie = self.get_property_cookie(window, self.window_atoms.ty, x::ATOM_ATOM, 10);
        let resolver = |reply: x::GetPropertyReply| Some(reply.value::<x::Atom>().to_vec());
        PropertyCookieWrapper::new(&self.connection, cookie).resolve(resolver)
    }

    fn get_override_redirect(&self, window: x::Window) -> XResult<bool> {
        self.connection
            .wait_for_reply(
                self.connection
                    .send_request(&x::GetWindowAttributes { window }),
            )
            .map(|w| w.override_redirect())
            .map_err(MaybeBadWindow::from)
    }

    fn get_pid(&self, window: x::Window) -> Option<u32> {
        let Some(pid) = self
            .connection
            .wait_for_reply(self.connection.send_request(&xcb::res::QueryClientIds {
                specs: &[xcb::res::ClientIdSpec {
                    client: window.resource_id(),
                    mask: xcb::res::ClientIdMask::LOCAL_CLIENT_PID,
                }],
            }))
            .ok()
            .and_then(|reply| Some(*reply.ids().next()?.value().first()?))
        else {
            warn!("Failed to get pid of window: {window:?}");
            return None;
        };
        Some(pid)
    }

    fn handle_property_change(
        &mut self,
        event: x::PropertyNotifyEvent,
        server_state: &mut super::RealServerState,
    ) {
        if self.handle_selection_property_change(&event) {
            return;
        }
        if event.state() == x::Property::Delete {
            debug!(
                "ignoring delete for property {:?}",
                get_atom_name(&self.connection, event.atom())
            );
            return;
        }

        let window = event.window();

        match event.atom() {
            x if x == x::ATOM_WM_HINTS => {
                if let Some(hints) = unwrap_or_skip_bad_window_ret!(self.get_wm_hints(window)) {
                    server_state.set_win_hints(window, hints);
                }
            }
            x if x == x::ATOM_WM_NORMAL_HINTS => {
                if let Some(hints) = unwrap_or_skip_bad_window_ret!(self.get_wm_size_hints(window))
                {
                    server_state.set_size_hints(window, hints);
                }
            }
            x if x == x::ATOM_WM_NAME => {
                let name = unwrap_or_skip_bad_window_ret!(self.get_wm_name(window)).unwrap();
                server_state.set_win_title(window, name);
            }
            x if x == self.atoms.net_wm_name => {
                let name = unwrap_or_skip_bad_window_ret!(self.get_net_wm_name(window)).unwrap();
                server_state.set_win_title(window, name);
            }
            x if x == x::ATOM_WM_CLASS => {
                let class = unwrap_or_skip_bad_window_ret!(self.get_wm_class(window)).unwrap();
                server_state.set_win_class(window, class);
            }
            x if x == self.atoms.motif_wm_hints => {
                if let Some(motif_hints) =
                    unwrap_or_skip_bad_window_ret!(self.get_motif_wm_hints(window))
                    && let Some(decorations) = motif_hints.decorations
                {
                    server_state.set_win_decorations(window, decorations);
                }
            }
            x if x == self.atoms.net_wm_user_time => {
                trace!("changed property _NET_WM_USER_TIME for {window:?}");
            }
            _ => {
                if log::log_enabled!(log::Level::Debug) {
                    debug!(
                        "changed property {:?} for {:?}",
                        get_atom_name(&self.connection, event.atom()),
                        window
                    );
                }
            }
        }
    }
}

xcb::atoms_struct! {
    #[derive(Clone, Debug)]
    struct Atoms {
        wl_surface_id => b"WL_SURFACE_ID" only_if_exists = false,
        wl_surface_serial => b"WL_SURFACE_SERIAL" only_if_exists = false,
        wm_protocols => b"WM_PROTOCOLS" only_if_exists = false,
        wm_take_focus => b"WM_TAKE_FOCUS" only_if_exists = false,
        wm_delete_window => b"WM_DELETE_WINDOW" only_if_exists = false,
        wm_transient_for => b"WM_TRANSIENT_FOR" only_if_exists = false,
        wm_state => b"WM_STATE" only_if_exists = false,
        wm_s0 => b"WM_S0" only_if_exists = false,
        net_wm_cm_s0 => b"_NET_WM_CM_S0" only_if_exists = false,
        wm_check => b"_NET_SUPPORTING_WM_CHECK" only_if_exists = false,
        net_wm_name => b"_NET_WM_NAME" only_if_exists = false,
        net_wm_user_time => b"_NET_WM_USER_TIME" only_if_exists = false,
        wm_pid => b"_NET_WM_PID" only_if_exists = false,
        net_wm_state => b"_NET_WM_STATE" only_if_exists = false,
        wm_fullscreen => b"_NET_WM_STATE_FULLSCREEN" only_if_exists = false,
        active_win => b"_NET_ACTIVE_WINDOW" only_if_exists = false,
        client_list => b"_NET_CLIENT_LIST" only_if_exists = false,
        supported => b"_NET_SUPPORTED" only_if_exists = false,
        motif_wm_hints => b"_MOTIF_WM_HINTS" only_if_exists = false,
        utf8_string => b"UTF8_STRING" only_if_exists = false,
        clipboard => b"CLIPBOARD" only_if_exists = false,
        clipboard_targets => b"_clipboard_targets" only_if_exists = false,
        targets => b"TARGETS" only_if_exists = false,
        save_targets => b"SAVE_TARGETS" only_if_exists = false,
        multiple => b"MULTIPLE" only_if_exists = false,
        timestamp => b"TIMESTAMP" only_if_exists = false,
        incr => b"INCR" only_if_exists = false,
        xsettings => b"_XSETTINGS_S0" only_if_exists = false,
        xsettings_settings => b"_XSETTINGS_SETTINGS" only_if_exists = false,
        resource_manager => b"RESOURCE_MANAGER" only_if_exists = false,
        primary => b"PRIMARY" only_if_exists = false,
        primary_targets => b"_primary_targets" only_if_exists = false,
        moveresize => b"_NET_WM_MOVERESIZE" only_if_exists = false,
    }
}

xcb::atoms_struct! {
    struct WindowTypes {
        ty => b"_NET_WM_WINDOW_TYPE" only_if_exists = false,
        normal => b"_NET_WM_WINDOW_TYPE_NORMAL" only_if_exists = false,
        dialog => b"_NET_WM_WINDOW_TYPE_DIALOG" only_if_exists = false,
        drag_n_drop => b"_NET_WM_WINDOW_TYPE_DND" only_if_exists = false,
        splash => b"_NET_WM_WINDOW_TYPE_SPLASH" only_if_exists = false,
        menu => b"_NET_WM_WINDOW_TYPE_MENU" only_if_exists = false,
        popup_menu => b"_NET_WM_WINDOW_TYPE_POPUP_MENU" only_if_exists = false,
        dropdown_menu => b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU" only_if_exists = false,
        utility => b"_NET_WM_WINDOW_TYPE_UTILITY" only_if_exists = false,
        tooltip => b"_NET_WM_WINDOW_TYPE_TOOLTIP" only_if_exists = false,
        combo => b"_NET_WM_WINDOW_TYPE_COMBO" only_if_exists = false,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowDims {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

bitflags! {
    /// From ICCCM spec.
    /// https://tronche.com/gui/x/icccm/sec-4.html#s-4.1.2.3
    pub struct WmSizeHintsFlags: u32 {
        const UserPosition = 1;
        const UserSize = 2;
        const ProgramPosition = 4;
        const ProgramSize = 8;
        const ProgramMinSize = 16;
        const ProgramMaxSize = 32;
        const ResizeIncrement = 64;
        const AspectRatios = 128;
        const BaseSize = 256;
        const Gravity = 512;
    }
}

bitflags! {
    /// https://tronche.com/gui/x/icccm/sec-4.html#s-4.1.2.4
    pub struct WmHintsFlags: u32 {
        const Input = 1;
        const WindowGroup = 64;
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct WinSize {
    pub width: i32,
    pub height: i32,
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct WmNormalHints {
    pub min_size: Option<WinSize>,
    pub max_size: Option<WinSize>,
}

impl From<[u32; 18]> for WmNormalHints {
    fn from(value: [u32; 18]) -> Self {
        let mut ret = Self::default();
        let flags = WmSizeHintsFlags::from_bits_truncate(value[0]);

        if flags.contains(WmSizeHintsFlags::ProgramMinSize) {
            ret.min_size = Some(WinSize {
                width: value[5] as _,
                height: value[6] as _,
            });
        }

        if flags.contains(WmSizeHintsFlags::ProgramMaxSize) {
            ret.max_size = Some(WinSize {
                width: value[7] as _,
                height: value[8] as _,
            });
        }

        ret
    }
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct WmHints {
    pub window_group: Option<x::Window>,
    pub accepts_input: bool,
}

impl From<[u32; 9]> for WmHints {
    fn from(value: [u32; 9]) -> Self {
        let mut ret = Self::default();
        let flags = WmHintsFlags::from_bits_truncate(value[0]);

        if flags.contains(WmHintsFlags::WindowGroup) {
            ret.window_group = Some(x::Window::new(value[8]));
        }

        // if input hint isn't present, set it to true anyways in case the client is misbehaving
        ret.accepts_input = true;
        if flags.contains(WmHintsFlags::Input) && value[1] == 0 {
            ret.accepts_input = false;
        }

        ret
    }
}

pub use motif::Decorations;
mod motif {
    use super::*;
    // Motif WM hints are incredibly poorly documented, I could only find this header:
    // https://www.opengroup.org/infosrv/openmotif/R2.1.30/motif/lib/Xm/MwmUtil.h
    // and these random Perl docs:
    // https://metacpan.org/pod/X11::Protocol::WM#_MOTIF_WM_HINTS

    bitflags! {
        struct HintsFlags: u32 {
            const Functions = 1;
            const Decorations = 2;
        }
    }

    bitflags! {
        #[derive(Debug, PartialEq, Eq, Clone, Copy)]
        pub(super) struct Functions: u32 {
            const All = 1;
            const Resize = 2;
            const Move = 4;
            const Minimize = 8;
            const Maximize = 16;
            const Close = 32;
        }
    }

    bitflags! {
        #[derive(Debug, PartialEq, Eq, Clone, Copy)]
        pub struct Decorations: u32 {
            const All = 1;
            const Border = 2;
            const Resizeh = 4;
            const TitleBar = 8;
            const Menu = 16;
            const Minimize = 32;
            const Maximize = 64;
        }
    }

    #[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
    pub(super) struct Hints {
        pub(super) functions: Option<Functions>,
        pub(super) decorations: Option<Decorations>,
    }

    impl From<[u32; 5]> for Hints {
        fn from(value: [u32; 5]) -> Self {
            let mut ret = Self::default();

            let flags = HintsFlags::from_bits_truncate(value[0]);

            if flags.contains(HintsFlags::Functions) {
                ret.functions = Some(Functions::from_bits_truncate(value[1]));
            }
            if flags.contains(HintsFlags::Decorations) {
                ret.decorations = Some(Decorations::from_bits_truncate(value[2]));
            }

            ret
        }
    }
    impl Decorations {
        pub fn is_clientside(&self) -> bool {
            self.is_empty()
        }

        pub fn is_serverside(&self) -> bool {
            !self.is_empty()
        }
    }

    impl From<Decorations> for zxdg_toplevel_decoration_v1::Mode {
        fn from(decorations: Decorations) -> Self {
            if decorations.is_empty() {
                zxdg_toplevel_decoration_v1::Mode::ClientSide
            } else {
                zxdg_toplevel_decoration_v1::Mode::ServerSide
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum WindowRole {
    #[default]
    Toplevel,
    Popup,
    /// A special type of toplevel which is constrained to a fixed size
    /// Commonly the window which displays while the main application is starting up
    Splash,
}
impl WindowRole {
    /// Define a toplevel or popup with no special properties
    pub fn new_basic(popup: bool) -> Self {
        if popup { Self::Popup } else { Self::Toplevel }
    }
    pub fn is_popup(&self) -> bool {
        *self == Self::Popup
    }
}

// An escape hatch for Yabridge, which needs to be a pop-up despite lack of an indicator
const POPUP_WM_CLASSES: [&str; 2] = [
    "yabridge-host.exe",    // wine 10.xx
    "yabridge-host.exe.so", // wine 9.xx
];
#[derive(Default)]
struct WindowRoleHeuristics {
    override_redirect: bool,
    has_transient_for: bool,
    window_types: Vec<x::Atom>,
    motif_wm_hints: Option<motif::Hints>,
    wm_class: Option<String>,
    wm_normal_hints: Option<WmNormalHints>,
}
impl WindowRoleHeuristics {
    fn guess_window_role(&self, window_atoms: &WindowTypes) -> WindowRole {
        if self.override_redirect {
            return WindowRole::Popup;
        }

        let mut motif_no_decor = false;
        if let Some(hints) = self.motif_wm_hints {
            motif_no_decor = hints.decorations.is_some_and(|d| d.is_clientside());
            // If the motif hints indicate the user shouldn't be able to do anything
            // to the window at all, it stands to reason it's probably a popup.
            if hints.functions.is_some_and(|f| f.is_empty()) {
                return WindowRole::Popup;
            }
        }
        if self
            .wm_class
            .as_ref()
            .is_some_and(|c| POPUP_WM_CLASSES.contains(&c.as_str()))
        {
            return WindowRole::Popup;
        }

        let forced_size = self.wm_normal_hints.is_some_and(|hints| {
            hints
                .min_size
                .zip(hints.max_size)
                .is_some_and(|(min, max)| min == max)
        });

        let mut window_types = self.window_types.clone();
        if self.window_types.is_empty() {
            if !self.override_redirect && self.has_transient_for {
                window_types = vec![window_atoms.dialog];
            } else {
                window_types = vec![window_atoms.normal];
            }
        }

        for ty in window_types {
            match ty {
                x if x == window_atoms.normal => return WindowRole::Toplevel,
                x if x == window_atoms.dialog => {
                    return WindowRole::new_basic(
                        self.has_transient_for && motif_no_decor && forced_size,
                    );
                }
                x if x == window_atoms.utility => {
                    return WindowRole::new_basic(
                        self.has_transient_for && motif_no_decor && forced_size,
                    );
                }
                x if x == window_atoms.splash => return WindowRole::Splash,
                x if [
                    window_atoms.menu,
                    window_atoms.popup_menu,
                    window_atoms.dropdown_menu,
                    window_atoms.tooltip,
                    window_atoms.drag_n_drop,
                    window_atoms.combo,
                ]
                .contains(&x) =>
                {
                    return WindowRole::Popup;
                }
                _ => {}
            };
        }

        WindowRole::Toplevel
    }

    fn log(&self, connection: &xcb::Connection) -> String {
        format!(
            "override_redirect: {}, has_transient_for: {}, window_types: {:?}, \
            motif_wm_hints: {:?}, wm_class: {:?}, wm_normal_hints: {:?}",
            self.override_redirect,
            self.has_transient_for,
            self.window_types
                .iter()
                .map(|t| get_atom_name(connection, *t))
                .collect::<Vec<_>>(),
            self.motif_wm_hints,
            self.wm_class,
            self.wm_normal_hints,
        )
    }
}

#[derive(Debug, Clone, Copy, num_enum::TryFromPrimitive)]
#[repr(u32)]
pub enum SetState {
    Remove,
    Add,
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, num_enum::TryFromPrimitive)]
#[repr(u32)]
pub enum WmState {
    Withdrawn = 0,
    Normal = 1,
    Iconic = 3,
}

#[derive(Debug, Copy, Clone, num_enum::TryFromPrimitive, num_enum::IntoPrimitive)]
#[repr(u32)]
pub enum MoveResizeDirection {
    SizeTopLeft,
    SizeTop,
    SizeTopRight,
    SizeRight,
    SizeBottomRight,
    SizeBottom,
    SizeBottomLeft,
    SizeLeft,
    Move,
    SizeKeyboard,
    MoveKeyboard,
    Cancel,
}

pub struct RealConnection {
    atoms: Atoms,
    connection: Rc<xcb::Connection>,
    outputs: HashMap<String, xcb::randr::Output>,
    primary_output: xcb::randr::Output,
}

impl RealConnection {
    fn new(connection: Rc<xcb::Connection>, atoms: Atoms) -> Self {
        Self {
            atoms,
            connection,
            outputs: Default::default(),
            primary_output: Xid::none(),
        }
    }

    fn update_outputs(&mut self, root: x::Window) {
        self.outputs.clear();
        let reply = self
            .connection
            .wait_for_reply(
                self.connection
                    .send_request(&xcb::randr::GetScreenResources { window: root }),
            )
            .expect("Couldn't grab screen resources");

        for output in reply.outputs().iter().copied() {
            let reply = self
                .connection
                .wait_for_reply(self.connection.send_request(&xcb::randr::GetOutputInfo {
                    output,
                    config_timestamp: reply.config_timestamp(),
                }))
                .expect("Couldn't get output info");

            let name = std::str::from_utf8(reply.name())
                .unwrap_or_else(|_| panic!("couldn't parse output name: {:?}", reply.name()));

            self.outputs.insert(name.to_string(), output);
        }

        self.primary_output = self
            .connection
            .wait_for_reply(
                self.connection
                    .send_request(&xcb::randr::GetOutputPrimary { window: root }),
            )
            .expect("Couldn't get primary output")
            .output();

        debug!(
            "new outputs: {:?} | primary: {:?}",
            self.outputs, self.primary_output
        );
    }

    fn root_window(&self) -> x::Window {
        self.connection.get_setup().roots().next().unwrap().root()
    }
}

impl XConnection for RealConnection {
    type X11Selection = Selection;
    fn set_window_dims(
        &mut self,
        window: x::Window,
        dims: crate::server::PendingSurfaceState,
    ) -> bool {
        trace!("set window dimensions {window:?} {dims:?}");
        unwrap_or_skip_bad_window!(
            self.connection.send_and_check_request(&x::ConfigureWindow {
                window,
                value_list: &[
                    x::ConfigWindow::X(dims.x),
                    x::ConfigWindow::Y(dims.y),
                    x::ConfigWindow::Width(dims.width as _),
                    x::ConfigWindow::Height(dims.height as _),
                ]
            }),
            return false
        );
        true
    }

    fn set_fullscreen(&mut self, window: x::Window, fullscreen: bool) {
        let data = if fullscreen {
            std::slice::from_ref(&self.atoms.wm_fullscreen)
        } else {
            &[]
        };

        if let Err(e) = self
            .connection
            .send_and_check_request(&x::ChangeProperty::<x::Atom> {
                mode: x::PropMode::Replace,
                window,
                property: self.atoms.net_wm_state,
                r#type: x::ATOM_ATOM,
                data,
            })
        {
            warn!("Failed to set fullscreen state on {window:?} ({e})");
        }
    }

    fn focus_window(&mut self, window: x::Window, output_name: Option<String>) {
        trace!("{window:?} {output_name:?}");
        if let Err(e) = self.connection.send_and_check_request(&x::SetInputFocus {
            focus: window,
            revert_to: x::InputFocus::None,
            time: x::CURRENT_TIME,
        }) {
            debug!("SetInputFocus failed ({window:?}: {e:?})");
            return;
        }
        if let Err(e) = self.connection.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window: self.root_window(),
            property: self.atoms.active_win,
            r#type: x::ATOM_WINDOW,
            data: &[window],
        }) {
            debug!("ChangeProperty failed ({window:?}: {e:?})");
        }
        if let Err(e) = self.connection.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window,
            property: self.atoms.wm_state,
            r#type: self.atoms.wm_state,
            data: &[WmState::Normal as u32, 0],
        }) {
            debug!("ChangeProperty failed ({window:?}: {e:?})");
        }

        if let Some(name) = output_name {
            let Some(output) = self.outputs.get(&name).copied() else {
                warn!("Couldn't find output {name}, primary output will be wrong");
                return;
            };
            if output == self.primary_output {
                debug!("primary output is already {name}");
                return;
            }

            if let Err(e) = self
                .connection
                .send_and_check_request(&xcb::randr::SetOutputPrimary { window, output })
            {
                warn!("Couldn't set output {name} as primary: {e:?}");
            } else {
                debug!("set {name} as primary output");
                self.primary_output = output;
            }
        } else {
            let _ = self
                .connection
                .send_and_check_request(&xcb::randr::SetOutputPrimary {
                    window,
                    output: Xid::none(),
                });
            self.primary_output = Xid::none();
        }
    }

    fn send_take_focus(&mut self, window: x::Window) {
        let resource_id = self.atoms.wm_take_focus.resource_id();
        let data = [resource_id, x::CURRENT_TIME, 0, 0, 0];
        let event = &x::ClientMessageEvent::new(
            window,
            self.atoms.wm_protocols,
            x::ClientMessageData::Data32(data),
        );
        unwrap_or_skip_bad_window_ret!(self.connection.send_and_check_request(&x::SendEvent {
            destination: x::SendEventDest::Window(window),
            propagate: false,
            event_mask: x::EventMask::empty(),
            event,
        }));
    }

    fn close_window(&mut self, window: x::Window) {
        let cookie = self.connection.send_request(&x::GetProperty {
            window,
            delete: false,
            property: self.atoms.wm_protocols,
            r#type: x::ATOM_ATOM,
            long_offset: 0,
            long_length: 10,
        });
        let reply = unwrap_or_skip_bad_window_ret!(self.connection.wait_for_reply(cookie));

        if reply
            .value::<x::Atom>()
            .contains(&self.atoms.wm_delete_window)
        {
            let data = [self.atoms.wm_delete_window.resource_id(), 0, 0, 0, 0];
            let event = &x::ClientMessageEvent::new(
                window,
                self.atoms.wm_protocols,
                x::ClientMessageData::Data32(data),
            );

            unwrap_or_skip_bad_window_ret!(self.connection.send_and_check_request(&x::SendEvent {
                destination: x::SendEventDest::Window(window),
                propagate: false,
                event_mask: x::EventMask::empty(),
                event,
            }));
        } else {
            unwrap_or_skip_bad_window_ret!(self.connection.send_and_check_request(&x::KillClient {
                resource: window.resource_id()
            }))
        }
    }

    fn unmap_window(&mut self, window: x::Window) {
        unwrap_or_skip_bad_window_ret!(
            self.connection
                .send_and_check_request(&x::UnmapWindow { window })
        );
    }

    fn raise_to_top(&mut self, window: x::Window) {
        unwrap_or_skip_bad_window_ret!(self.connection.send_and_check_request(
            &x::ConfigureWindow {
                window,
                value_list: &[x::ConfigWindow::StackMode(x::StackMode::Above)],
            }
        ));
    }
}

fn get_atom_name(connection: &xcb::Connection, atom: x::Atom) -> String {
    match connection.wait_for_reply(connection.send_request(&x::GetAtomName { atom })) {
        Ok(reply) => reply.name().to_string(),
        Err(err) => {
            warn!("<error getting atom name: {err:?}> {atom:?}");
            format!("ATOM_{}", atom.resource_id())
        }
    }
}
