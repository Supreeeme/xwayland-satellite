use super::{XState, get_atom_name};
use crate::server::selection::{
    Clipboard, ForeignSelection, MAX_CLIPBOARD_SIZE, Primary, SelectionType,
};
use crate::{RealServerState, X11Selection};
use log::{debug, warn};
use rustix::event::{PollFd, PollFlags, poll};
use smithay_client_toolkit::data_device_manager::{ReadPipe, WritePipe};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{ErrorKind, Write};
use std::os::fd::AsFd;
use std::rc::Rc;
use std::time::{Duration, Instant};
use xcb::x;

const MAX_SELECTION_TARGETS: u32 = 4096;
const MAX_PENDING_TRANSFERS: usize = 16;
const INCR_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct SelectionTargetId {
    name: String,
    target: x::Atom,
    source: Option<String>,
}

struct PipeChunk {
    data: Vec<u8>,
    written: usize,
}

// A late reply to an expired conversion must never reach the next request.
struct Requestor {
    connection: Rc<xcb::Connection>,
    window: x::Window,
}

impl Drop for Requestor {
    fn drop(&mut self) {
        if let Err(error) = self.connection.send_and_check_request(&x::DestroyWindow {
            window: self.window,
        }) {
            warn!("Could not destroy selection requestor: {error}");
        }
    }
}

struct X11Transfer {
    requestor: Requestor,
    target: x::Atom,
    pipe: WritePipe,
    incr: bool,
    deadline: Instant,
    chunk: Option<PipeChunk>,
}

struct X11Transfers {
    connection: Rc<xcb::Connection>,
    parent: x::Window,
    selection: x::Atom,
    property: x::Atom,
    incr: x::Atom,
    active: Option<X11Transfer>,
}

pub struct Selection {
    mimes: Vec<SelectionTargetId>,
    waiting: RefCell<VecDeque<(x::Atom, WritePipe)>>,
}

impl X11Selection for Selection {
    fn mime_types(&self) -> Vec<&str> {
        self.mimes
            .iter()
            .map(|target| target.name.as_str())
            .collect()
    }

    fn write_to(&self, mime: &str, pipe: WritePipe) {
        let Some(target) = self.mimes.iter().find(|target| target.name == mime) else {
            warn!("Could not find mime type {mime}");
            return;
        };
        let mut waiting = self.waiting.borrow_mut();
        if waiting.len() >= MAX_PENDING_TRANSFERS {
            warn!("Too many pending X11 selection requests");
            return;
        }
        if let Err(error) = rustix::fs::fcntl_getfl(&pipe)
            .and_then(|flags| rustix::fs::fcntl_setfl(&pipe, flags | rustix::fs::OFlags::NONBLOCK))
        {
            warn!("Could not configure clipboard pipe: {error}");
            return;
        }
        // Some X11 clients can only serve one INCR conversion at a time.
        waiting.push_back((target.target, pipe));
    }
}

impl X11Transfers {
    fn convert(
        &self,
        target: x::Atom,
        time: x::Timestamp,
    ) -> Result<Requestor, xcb::ProtocolError> {
        let window = self.connection.generate_id();
        self.connection.send_and_check_request(&x::CreateWindow {
            wid: window,
            width: 1,
            height: 1,
            depth: 0,
            parent: self.parent,
            x: 0,
            y: 0,
            border_width: 0,
            class: x::WindowClass::InputOnly,
            visual: x::COPY_FROM_PARENT,
            value_list: &[x::Cw::EventMask(x::EventMask::PROPERTY_CHANGE)],
        })?;
        let requestor = Requestor {
            connection: self.connection.clone(),
            window,
        };
        self.connection
            .send_and_check_request(&x::ConvertSelection {
                requestor: window,
                selection: self.selection,
                target,
                property: self.property,
                time,
            })?;
        Ok(requestor)
    }

    fn delete_property(&self, window: x::Window) {
        if let Err(error) = self.connection.send_and_check_request(&x::DeleteProperty {
            window,
            property: self.property,
        }) {
            warn!("Could not acknowledge selection property: {error}");
        }
    }

    fn handle_notify(&mut self, event: &x::SelectionNotifyEvent) {
        let Some(active) = &self.active else { return };
        if active.requestor.window != event.requestor()
            || active.target != event.target()
            || active.incr
            || active.chunk.is_some()
        {
            return;
        }
        if event.property() == x::ATOM_NONE {
            self.active = None;
        } else if event.property() == self.property {
            self.read_property();
        }
    }

    fn check_for_incr(&mut self, event: &x::PropertyNotifyEvent) -> bool {
        debug_assert_eq!(event.state(), x::Property::NewValue);
        if self.active.as_ref().is_some_and(|active| {
            active.requestor.window == event.window()
                && self.property == event.atom()
                && active.incr
                && active.chunk.is_none()
        }) {
            self.read_property();
            true
        } else {
            false
        }
    }

    fn read_property(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        let window = active.requestor.window;
        // Deleting an INCR property requests the next chunk. Wait for the pipe first.
        let request = self.connection.send_request(&x::GetProperty {
            delete: false,
            window,
            property: self.property,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: (MAX_CLIPBOARD_SIZE / 4) as u32,
        });
        let reply = match self.connection.wait_for_reply(request) {
            Ok(reply) => reply,
            Err(error) => {
                warn!("Could not read X11 selection property: {error}");
                self.active = None;
                return;
            }
        };
        if reply.r#type() == self.incr {
            if active.incr || reply.format() != 32 || reply.bytes_after() != 0 {
                warn!("Invalid X11 INCR header");
                self.active = None;
                return;
            }
            active.incr = true;
            active.deadline = Instant::now() + INCR_IDLE_TIMEOUT;
            self.delete_property(window);
            return;
        }

        let data = match reply.format() {
            8 => Some(reply.value::<u8>()),
            // SAFETY: u32 has no padding and every byte is a valid u8.
            32 => Some(unsafe { reply.value::<u32>().align_to::<u8>().1 }),
            _ => None,
        };
        if let Some(data) = data.filter(|data| !data.is_empty() && reply.bytes_after() == 0) {
            active.chunk = Some(PipeChunk {
                data: data.to_vec(),
                written: 0,
            });
            active.deadline = Instant::now() + TRANSFER_IDLE_TIMEOUT;
            return;
        }

        if reply.bytes_after() != 0 || data.is_none() {
            warn!("Invalid or oversized X11 selection property");
        }
        self.delete_property(window);
        self.active = None;
    }

    fn write_ready(&mut self, events: PollFlags, now: Instant) {
        let Some(active) = &mut self.active else {
            return;
        };
        if events.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
            self.active = None;
            return;
        }
        if now >= active.deadline {
            warn!("X11 selection transfer timed out");
            self.active = None;
            return;
        }
        let Some(chunk) = active
            .chunk
            .as_mut()
            .filter(|_| events.contains(PollFlags::OUT))
        else {
            return;
        };
        match active.pipe.write(&chunk.data[chunk.written..]) {
            Ok(0) => {
                self.active = None;
                return;
            }
            Ok(written) => {
                chunk.written += written;
                active.deadline = now + TRANSFER_IDLE_TIMEOUT;
                if chunk.written < chunk.data.len() {
                    return;
                }
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                return;
            }
            Err(error) => {
                warn!("Could not write clipboard pipe: {error}");
                self.active = None;
                return;
            }
        }
        let window = active.requestor.window;
        if active.incr {
            active.chunk = None;
            active.deadline = now + INCR_IDLE_TIMEOUT;
            self.delete_property(window);
        } else {
            self.delete_property(window);
            self.active = None;
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.active.as_ref().map(|request| request.deadline)
    }
}

struct WaylandIncrInfo {
    data: Vec<u8>,
    start: usize,
    property: x::Atom,
    target_window: x::Window,
    target_type: x::Atom,
    max_req_bytes: usize,
    expires_at: Instant,
}

struct WaylandSelection<T: SelectionType> {
    mimes: Vec<SelectionTargetId>,
    inner: ForeignSelection<T>,
}

impl WaylandIncrInfo {
    /// Send one chunk in response to deletion. Return true on completion or error.
    fn send_chunk(&mut self, connection: &xcb::Connection) -> bool {
        let incr_data = self;

        let incr_end = std::cmp::min(
            incr_data.max_req_bytes + incr_data.start,
            incr_data.data.len(),
        );

        if let Err(e) = connection.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Append,
            window: incr_data.target_window,
            property: incr_data.property,
            r#type: incr_data.target_type,
            data: &incr_data.data[incr_data.start..incr_end],
        }) {
            warn!("failed to write selection data: {e:?}");
            return true;
        }

        if incr_data.start == incr_end {
            debug!(
                "completed incr for mime {}",
                get_atom_name(connection, incr_data.target_type)
            );
            return true;
        }
        incr_data.start = incr_end;
        incr_data.expires_at = Instant::now() + INCR_IDLE_TIMEOUT;
        false
    }
}

enum CurrentSelection<T: SelectionType> {
    X11(Rc<Selection>),
    Wayland(WaylandSelection<T>),
}

struct SelectionData<T: SelectionType> {
    transfers: X11Transfers,
    targets_request: Option<Requestor>,
    last_selection_timestamp: x::Timestamp,
    atom: x::Atom,
    current_selection: Option<CurrentSelection<T>>,
}

enum RequestResult {
    Success,
    Refuse,
    Async(ReadPipe),
}

enum TransferRead {
    Reading(ReadPipe),
    Ready,
    Refused,
}

struct PendingTransfer {
    read: TransferRead,
    refusals_after: usize,
    data: Vec<u8>,
    requestor: x::Window,
    property: x::Atom,
    target: x::Atom,
    selection: x::Atom,
    time: x::Timestamp,
    max_req_bytes: usize,
    expires_at: Instant,
}

impl PendingTransfer {
    fn key(&self) -> (x::Window, x::Atom, x::Atom, x::Timestamp) {
        (self.requestor, self.selection, self.target, self.time)
    }
}

// This is a trait so that we can use &dyn
trait SelectionDataImpl {
    fn set_owner(&self, connection: &xcb::Connection, wm_window: x::Window) -> bool;
    fn handle_new_owner(&mut self, atoms: &super::Atoms, owner: x::Window, timestamp: x::Timestamp);
    fn handle_target_list(
        &mut self,
        connection: &xcb::Connection,
        atoms: &super::Atoms,
        event: &x::SelectionNotifyEvent,
        server_state: &mut RealServerState,
    );
    fn transfers(&mut self) -> &mut X11Transfers;
    fn handle_selection_request(
        &mut self,
        connection: &xcb::Connection,
        atoms: &super::Atoms,
        request: &x::SelectionRequestEvent,
    ) -> RequestResult;
    fn selection_clear(&mut self);
}

impl<T: SelectionType> SelectionData<T> {
    fn new(
        connection: &Rc<xcb::Connection>,
        parent: x::Window,
        atom: x::Atom,
        property: x::Atom,
        incr: x::Atom,
    ) -> Self {
        Self {
            transfers: X11Transfers {
                connection: connection.clone(),
                parent,
                selection: atom,
                property,
                incr,
                active: None,
            },
            targets_request: None,
            last_selection_timestamp: x::CURRENT_TIME,
            atom,
            current_selection: None,
        }
    }

    fn start_conversion(&mut self) -> bool {
        if self.transfers.active.is_some() {
            return false;
        }
        let Some(CurrentSelection::X11(source)) = &self.current_selection else {
            return false;
        };
        let Some((target, pipe)) = source.waiting.borrow_mut().pop_front() else {
            return false;
        };
        match self
            .transfers
            .convert(target, self.last_selection_timestamp)
        {
            Ok(requestor) => {
                self.transfers.active = Some(X11Transfer {
                    requestor,
                    target,
                    pipe,
                    incr: false,
                    deadline: Instant::now() + TRANSFER_IDLE_TIMEOUT,
                    chunk: None,
                });
            }
            Err(error) => warn!("Could not request selection data: {error}"),
        }
        true
    }

    fn set_from_wayland(
        &mut self,
        connection: &xcb::Connection,
        wm_window: x::Window,
        selection: ForeignSelection<T>,
    ) {
        let mut mimes = Vec::new();
        let mut offer = |name: &str, source: Option<String>| {
            if name.is_empty() || name.len() > u16::MAX as usize {
                return;
            }
            match connection.wait_for_reply(connection.send_request(&x::InternAtom {
                only_if_exists: false,
                name: name.as_bytes(),
            })) {
                Ok(reply) => mimes.push(SelectionTargetId {
                    name: name.to_owned(),
                    target: reply.atom(),
                    source,
                }),
                Err(error) => warn!("Could not intern selection target: {error}"),
            }
        };
        for mime in &selection.mime_types {
            offer(mime, None);
        }
        let has_mime = |name| selection.mime_types.iter().any(|mime| mime == name);
        if has_mime("text/plain;charset=utf-8") && !has_mime("UTF8_STRING") {
            offer("UTF8_STRING", Some("text/plain;charset=utf-8".into()));
        }
        if self.set_owner(connection, wm_window) {
            self.selection_clear();
            self.current_selection = Some(CurrentSelection::Wayland(WaylandSelection {
                mimes,
                inner: selection,
            }));
            debug!("{} set from Wayland", get_atom_name(connection, self.atom));
        }
    }
}

impl<T: SelectionType> SelectionDataImpl for SelectionData<T> {
    fn set_owner(&self, connection: &xcb::Connection, wm_window: x::Window) -> bool {
        if let Err(e) = connection.send_and_check_request(&x::SetSelectionOwner {
            owner: wm_window,
            selection: self.atom,
            time: self.last_selection_timestamp,
        }) {
            warn!(
                "Could not become owner of {}: {e:?}",
                get_atom_name(connection, self.atom)
            );
            return false;
        };

        match connection.wait_for_reply(connection.send_request(&x::GetSelectionOwner {
            selection: self.atom,
        })) {
            Ok(reply) if reply.owner() == wm_window => true,
            Ok(reply) => {
                warn!(
                    "Could not become owner of {} (owned by {:?})",
                    get_atom_name(connection, self.atom),
                    reply.owner()
                );
                false
            }
            Err(e) => {
                warn!(
                    "Could not validate ownership of {}: {e:?}",
                    get_atom_name(connection, self.atom)
                );
                false
            }
        }
    }

    fn selection_clear(&mut self) {
        self.targets_request = None;
        // Only an accepted conversion outlives its owner (ICCCM §2.2).
        self.current_selection = None;
    }

    fn handle_new_owner(
        &mut self,
        atoms: &super::Atoms,
        owner: x::Window,
        timestamp: x::Timestamp,
    ) {
        self.selection_clear();
        self.last_selection_timestamp = timestamp;
        if owner == x::WINDOW_NONE {
            return;
        }
        match self.transfers.convert(atoms.targets, timestamp) {
            Ok(requestor) => self.targets_request = Some(requestor),
            Err(error) => warn!("Could not request selection targets: {error}"),
        }
    }

    fn handle_target_list(
        &mut self,
        connection: &xcb::Connection,
        atoms: &super::Atoms,
        event: &x::SelectionNotifyEvent,
        server_state: &mut RealServerState,
    ) {
        let Some(requestor) = self
            .targets_request
            .take_if(|request| request.window == event.requestor())
        else {
            return;
        };
        if event.property() != self.transfers.property {
            return;
        }
        let reply = match connection.wait_for_reply(connection.send_request(&x::GetProperty {
            delete: true,
            window: requestor.window,
            property: event.property(),
            r#type: x::ATOM_ATOM,
            long_offset: 0,
            long_length: MAX_SELECTION_TARGETS,
        })) {
            Ok(reply) => reply,
            Err(error) => {
                warn!("Could not obtain target list: {error}");
                return;
            }
        };
        if reply.r#type() != x::ATOM_ATOM || reply.format() != 32 || reply.bytes_after() != 0 {
            warn!("Invalid or oversized X11 selection target list");
            return;
        }

        let mut seen = std::collections::HashSet::new();
        let names: Vec<_> = reply
            .value::<x::Atom>()
            .iter()
            .copied()
            .filter(|atom| {
                ![
                    x::ATOM_NONE,
                    atoms.targets,
                    atoms.multiple,
                    atoms.save_targets,
                ]
                .contains(atom)
                    && seen.insert(*atom)
            })
            .map(|target| {
                (
                    target,
                    connection.send_request(&x::GetAtomName { atom: target }),
                )
            })
            .collect();
        let mimes: Vec<_> = names
            .into_iter()
            .filter_map(|(target, cookie)| {
                let name = connection.wait_for_reply(cookie).ok()?.name().to_string();
                if name.is_empty() || name.contains('\0') {
                    return None;
                }
                Some(SelectionTargetId {
                    name,
                    target,
                    source: None,
                })
            })
            .collect();
        if mimes.is_empty() {
            return;
        }

        let selection = Rc::new(Selection {
            mimes,
            waiting: RefCell::default(),
        });
        server_state.set_selection_source::<T>(&selection);
        self.current_selection = Some(CurrentSelection::X11(selection));
        debug!("{} set from X11", get_atom_name(connection, self.atom));
    }

    fn transfers(&mut self) -> &mut X11Transfers {
        &mut self.transfers
    }

    fn handle_selection_request(
        &mut self,
        connection: &xcb::Connection,
        atoms: &super::Atoms,
        request: &x::SelectionRequestEvent,
    ) -> RequestResult {
        let Some(CurrentSelection::Wayland(WaylandSelection { mimes, inner })) =
            &mut self.current_selection
        else {
            warn!("Got selection request, but we don't seem to be the selection owner");
            return RequestResult::Refuse;
        };

        let req_target = request.target();
        if req_target == atoms.targets {
            let mut targets = Vec::with_capacity(mimes.len() + 1);
            targets.push(atoms.targets);
            for t in mimes.iter() {
                if t.target != atoms.targets {
                    targets.push(t.target);
                }
            }
            let targets: Box<[x::Atom]> = targets.into_boxed_slice();

            let property = if request.property() == x::ATOM_NONE {
                request.target()
            } else {
                request.property()
            };

            match connection.send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: request.requestor(),
                property,
                r#type: x::ATOM_ATOM,
                data: &targets,
            }) {
                Ok(_) => RequestResult::Success,
                Err(e) => {
                    warn!("Failed to set targets for selection request: {e:?}");
                    RequestResult::Refuse
                }
            }
        } else {
            let Some(target) = mimes.iter().find(|t| t.target == req_target) else {
                if log::log_enabled!(log::Level::Debug) {
                    let name = get_atom_name(connection, req_target);
                    debug!(
                        "refusing selection request because given atom could not be found ({name})"
                    );
                }
                return RequestResult::Refuse;
            };

            let mime_name = target
                .source
                .as_ref()
                .cloned()
                .unwrap_or_else(|| target.name.clone());
            match inner.receive_async(mime_name) {
                Ok(pipe) => RequestResult::Async(pipe),
                Err(e) => {
                    warn!("Failed to receive selection from Wayland: {e:?}");
                    RequestResult::Refuse
                }
            }
        }
    }
}

pub(super) struct SelectionState {
    clipboard: SelectionData<Clipboard>,
    primary: SelectionData<Primary>,
    pending_transfers: Vec<PendingTransfer>,
    // An accepted conversion outlives the current selection owner (ICCCM §2.2).
    incr_transfers: Vec<WaylandIncrInfo>,
}

impl SelectionState {
    pub(super) fn new(
        connection: &Rc<xcb::Connection>,
        parent: x::Window,
        atoms: &super::Atoms,
    ) -> Self {
        Self {
            clipboard: SelectionData::new(
                connection,
                parent,
                atoms.clipboard,
                atoms.clipboard_targets,
                atoms.incr,
            ),
            primary: SelectionData::new(
                connection,
                parent,
                atoms.primary,
                atoms.primary_targets,
                atoms.incr,
            ),
            pending_transfers: Vec::new(),
            incr_transfers: Vec::new(),
        }
    }
}

impl XState {
    pub(crate) fn set_clipboard(&mut self, selection: ForeignSelection<Clipboard>) {
        self.selection_state.clipboard.set_from_wayland(
            &self.connection,
            self.wm_window,
            selection,
        );
    }

    pub(crate) fn set_primary_selection(&mut self, selection: ForeignSelection<Primary>) {
        self.selection_state
            .primary
            .set_from_wayland(&self.connection, self.wm_window, selection);
    }

    pub(super) fn handle_selection_event(
        &mut self,
        event: &xcb::Event,
        server_state: &mut RealServerState,
    ) -> bool {
        macro_rules! get_selection_data {
            ($selection:expr) => {
                match $selection {
                    x if x == self.atoms.clipboard => {
                        &mut self.selection_state.clipboard as &mut dyn SelectionDataImpl
                    }
                    x if x == self.atoms.primary => &mut self.selection_state.primary as _,
                    _ => return true,
                }
            };
        }
        match event {
            xcb::Event::X(x::Event::SelectionClear(e)) => {
                let data = get_selection_data!(e.selection());
                data.selection_clear();
            }
            xcb::Event::X(x::Event::DestroyNotify(e)) => {
                self.selection_state
                    .incr_transfers
                    .retain(|t| t.target_window != e.window());
                self.selection_state
                    .pending_transfers
                    .retain(|t| t.requestor != e.window());
                return false;
            }
            xcb::Event::X(x::Event::SelectionNotify(e)) => {
                let data = get_selection_data!(e.selection());
                if e.target() == self.atoms.targets {
                    data.handle_target_list(&self.connection, &self.atoms, e, server_state);
                } else {
                    data.transfers().handle_notify(e);
                }
            }
            xcb::Event::X(x::Event::SelectionRequest(e)) => {
                let data = get_selection_data!(e.selection());
                let property = if e.property() == x::ATOM_NONE {
                    e.target()
                } else {
                    e.property()
                };
                let send_notify = |property| {
                    if let Err(e) = self.connection.send_and_check_request(&x::SendEvent {
                        propagate: false,
                        destination: x::SendEventDest::Window(e.requestor()),
                        event_mask: x::EventMask::empty(),
                        event: &x::SelectionNotifyEvent::new(
                            e.time(),
                            e.requestor(),
                            e.selection(),
                            e.target(),
                            property,
                        ),
                    }) {
                        warn!("Failed to send selection request notify: {e:?}");
                    };
                };
                let refuse = |pending: &mut [PendingTransfer]| {
                    let key = (e.requestor(), e.selection(), e.target(), e.time());
                    if let Some(older) = pending.iter_mut().rev().find(|t| t.key() == key) {
                        older.refusals_after += 1;
                    } else {
                        send_notify(x::ATOM_NONE);
                    }
                };
                let success = || send_notify(property);

                if log::log_enabled!(log::Level::Debug) {
                    let target = get_atom_name(&self.connection, e.target());
                    let selection = get_atom_name(&self.connection, e.selection());
                    debug!("Got selection request for target {target} (selection: {selection})");
                }

                if self
                    .selection_state
                    .incr_transfers
                    .iter()
                    .any(|t| t.target_window == e.requestor() && t.property == property)
                    || self.selection_state.pending_transfers.iter().any(|t| {
                        t.requestor == e.requestor()
                            && t.property == property
                            && (t.selection != e.selection() || e.target() == self.atoms.targets)
                    })
                    || (e.target() != self.atoms.targets
                        && self.selection_state.pending_transfers.len()
                            + self.selection_state.incr_transfers.len()
                            >= MAX_PENDING_TRANSFERS)
                {
                    warn!("Selection property busy or transfer limit reached");
                    refuse(&mut self.selection_state.pending_transfers);
                    return true;
                }

                match data.handle_selection_request(&self.connection, &self.atoms, e) {
                    RequestResult::Success => success(),
                    RequestResult::Refuse => refuse(&mut self.selection_state.pending_transfers),
                    RequestResult::Async(pipe) => {
                        for older in &mut self.selection_state.pending_transfers {
                            if older.requestor == e.requestor()
                                && older.property == property
                                && older.selection == e.selection()
                            {
                                older.read = TransferRead::Refused;
                                older.data = Vec::new();
                            }
                        }
                        self.selection_state
                            .pending_transfers
                            .push(PendingTransfer {
                                read: TransferRead::Reading(pipe),
                                refusals_after: 0,
                                data: Vec::new(),
                                requestor: e.requestor(),
                                property,
                                target: e.target(),
                                selection: e.selection(),
                                time: e.time(),
                                max_req_bytes: self.max_req_bytes,
                                expires_at: Instant::now() + TRANSFER_IDLE_TIMEOUT,
                            });
                        self.flush_ready_transfers();
                    }
                }
            }

            xcb::Event::XFixes(xcb::xfixes::Event::SelectionNotify(e)) => match e.selection() {
                x if x == self.atoms.clipboard || x == self.atoms.primary => match e.subtype() {
                    xcb::xfixes::SelectionEvent::SetSelectionOwner => {
                        if e.owner() == self.wm_window {
                            return true;
                        }

                        let data = get_selection_data!(x);

                        data.handle_new_owner(&self.atoms, e.owner(), e.timestamp());
                    }
                    xcb::xfixes::SelectionEvent::SelectionClientClose
                    | xcb::xfixes::SelectionEvent::SelectionWindowDestroy => {
                        debug!("Selection owner destroyed, selection will be unset");
                        get_selection_data!(x).selection_clear();
                    }
                },
                x if x == self.atoms.xsettings => match e.subtype() {
                    xcb::xfixes::SelectionEvent::SelectionClientClose
                    | xcb::xfixes::SelectionEvent::SelectionWindowDestroy => {
                        debug!("Xsettings owner disappeared, reacquiring");
                        self.set_xsettings_owner();
                    }
                    _ => {}
                },
                _ => {}
            },
            _ => return false,
        }

        true
    }

    /// Check if a PropertyNotifyEvent refers to a supported selection property, then make progress
    /// on an incremental data transfer if that property is in that process.
    /// Returns `true` if an attempt at progressing the data transfer was made, whether or not it
    /// succeeded, and `false` otherwise (e.g. the event does not target a selection property or
    /// that property is not in the process of an incremental data transfer)
    pub(super) fn handle_selection_property_change(
        &mut self,
        event: &x::PropertyNotifyEvent,
    ) -> bool {
        let state = &mut self.selection_state;
        if event.state() == x::Property::Delete {
            let active = &mut state.incr_transfers;
            let Some(i) = active
                .iter()
                .position(|t| t.target_window == event.window() && t.property == event.atom())
            else {
                return false;
            };
            if active[i].send_chunk(&self.connection) {
                active.swap_remove(i);
            }
            return true;
        }
        state.primary.transfers.check_for_incr(event)
            || state.clipboard.transfers.check_for_incr(event)
    }

    fn send_selection_notify(
        connection: &xcb::Connection,
        transfer: &PendingTransfer,
        property: x::Atom,
    ) {
        if let Err(e) = connection.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(transfer.requestor),
            event_mask: x::EventMask::empty(),
            event: &x::SelectionNotifyEvent::new(
                transfer.time,
                transfer.requestor,
                transfer.selection,
                transfer.target,
                property,
            ),
        }) {
            warn!("Failed to send selection request notify: {e:?}");
        }
    }

    fn complete_transfer(&mut self, transfer: &mut PendingTransfer) {
        let data_len = transfer.data.len();
        let data = std::mem::take(&mut transfer.data);

        if data_len > transfer.max_req_bytes {
            if let Err(e) = self
                .connection
                .send_and_check_request(&x::ChangeWindowAttributes {
                    window: transfer.requestor,
                    value_list: &[x::Cw::EventMask(x::EventMask::PROPERTY_CHANGE)],
                })
            {
                warn!("Failed to set up property change notifications: {e:?}");
                Self::send_selection_notify(&self.connection, transfer, x::ATOM_NONE);
            } else if let Err(e) = self.connection.send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: transfer.requestor,
                property: transfer.property,
                r#type: self.atoms.incr,
                data: &[data_len as u32],
            }) {
                warn!("Failed to set incr property for large transfer: {e:?}");
                Self::send_selection_notify(&self.connection, transfer, x::ATOM_NONE);
            } else {
                debug!(
                    "beginning incr for {}",
                    get_atom_name(&self.connection, transfer.target)
                );
                self.selection_state.incr_transfers.push(WaylandIncrInfo {
                    expires_at: Instant::now() + INCR_IDLE_TIMEOUT,
                    data,
                    start: 0,
                    target_window: transfer.requestor,
                    property: transfer.property,
                    target_type: transfer.target,
                    max_req_bytes: transfer.max_req_bytes,
                });
                Self::send_selection_notify(&self.connection, transfer, transfer.property);
            }
        } else {
            match self.connection.send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: transfer.requestor,
                property: transfer.property,
                r#type: transfer.target,
                data: &data,
            }) {
                Ok(_) => {
                    Self::send_selection_notify(&self.connection, transfer, transfer.property);
                }
                Err(e) => {
                    warn!("Failed setting selection property: {e:?}");
                    Self::send_selection_notify(&self.connection, transfer, x::ATOM_NONE);
                }
            }
        }
    }

    fn flush_ready_transfers(&mut self) {
        let mut pending = std::mem::take(&mut self.selection_state.pending_transfers);
        // ICCCM requires notifications for identical request keys in arrival order.
        while let Some(index) = pending.iter().enumerate().position(|(index, transfer)| {
            !matches!(transfer.read, TransferRead::Reading(_))
                && !pending[..index]
                    .iter()
                    .any(|older| older.key() == transfer.key())
        }) {
            let mut transfer = pending.remove(index);
            if matches!(transfer.read, TransferRead::Ready) {
                self.complete_transfer(&mut transfer);
            } else {
                Self::send_selection_notify(&self.connection, &transfer, x::ATOM_NONE);
            }
            for _ in 0..transfer.refusals_after {
                Self::send_selection_notify(&self.connection, &transfer, x::ATOM_NONE);
            }
        }
        self.selection_state.pending_transfers = pending;
    }

    fn process_pending_clipboard_transfers(&mut self, events: &[PollFlags]) {
        use std::io::Read;

        let now = Instant::now();
        self.selection_state
            .incr_transfers
            .retain(|t| t.expires_at > now);
        let mut events = events.iter();
        for transfer in &mut self.selection_state.pending_transfers {
            let TransferRead::Reading(pipe) = &mut transfer.read else {
                continue;
            };
            let readable = events.next().is_some_and(|flags| !flags.is_empty());
            if now >= transfer.expires_at {
                warn!("Clipboard transfer timed out");
                transfer.read = TransferRead::Refused;
                transfer.data = Vec::new();
                continue;
            }
            if !readable {
                continue;
            }
            // Yield to the rest of the event loop even if the writer never pauses.
            let mut buf = [0u8; 4096];
            for _ in 0..16 {
                match pipe.read(&mut buf) {
                    Ok(0) => {
                        transfer.read = TransferRead::Ready;
                        break;
                    }
                    Ok(n) if transfer.data.len() + n <= MAX_CLIPBOARD_SIZE => {
                        transfer.data.extend_from_slice(&buf[..n]);
                        transfer.expires_at = now + TRANSFER_IDLE_TIMEOUT;
                    }
                    Ok(_) => {
                        warn!("Clipboard transfer exceeds the size limit");
                        transfer.read = TransferRead::Refused;
                        transfer.data = Vec::new();
                        break;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        warn!("Error reading clipboard pipe: {e:?}");
                        transfer.read = TransferRead::Refused;
                        transfer.data = Vec::new();
                        break;
                    }
                }
            }
        }
        self.flush_ready_transfers();
    }

    pub(crate) fn poll_events(&mut self, mut base: [PollFd<'_>; 4]) -> rustix::io::Result<bool> {
        // Drain XFixes owner changes before issuing the next queued request.
        // Checked conversions can themselves buffer X events, so poll again on the next turn.
        let clipboard_started = self.selection_state.clipboard.start_conversion();
        let primary_started = self.selection_state.primary.start_conversion();
        if clipboard_started || primary_started {
            return Ok(false);
        }
        let timeout = self.poll_timeout();
        if timeout.is_none() {
            poll(&mut base, None)?;
            return Ok(!base[3].revents().is_empty());
        }

        let (quit, reads, clipboard_ready, primary_ready) = {
            let clipboard = &self.selection_state.clipboard.transfers;
            let primary = &self.selection_state.primary.transfers;
            let mut fds = Vec::from(base);
            for transfer in &self.selection_state.pending_transfers {
                if let TransferRead::Reading(pipe) = &transfer.read {
                    fds.push(PollFd::from_borrowed_fd(pipe.as_fd(), PollFlags::IN));
                }
            }
            let read_end = fds.len();
            let [clipboard_index, primary_index] = [clipboard, primary].map(|transfers| {
                let request = transfers.active.as_ref()?;
                // Detect a closed reader even while waiting for the next INCR chunk.
                let flags = if request.chunk.is_some() {
                    PollFlags::OUT
                } else {
                    PollFlags::empty()
                };
                let index = fds.len();
                fds.push(PollFd::new(&request.pipe, flags));
                Some(index)
            });
            poll(&mut fds, timeout.as_ref())?;
            let ready = |index: Option<usize>| {
                index.map_or(PollFlags::empty(), |index| fds[index].revents())
            };
            (
                !fds[3].revents().is_empty(),
                fds[4..read_end]
                    .iter()
                    .map(PollFd::revents)
                    .collect::<Vec<_>>(),
                ready(clipboard_index),
                ready(primary_index),
            )
        };

        if !quit {
            self.process_pending_clipboard_transfers(&reads);
            let now = Instant::now();
            self.selection_state
                .clipboard
                .transfers
                .write_ready(clipboard_ready, now);
            self.selection_state
                .primary
                .transfers
                .write_ready(primary_ready, now);
        }
        Ok(quit)
    }

    fn poll_timeout(&self) -> Option<rustix::event::Timespec> {
        let now = Instant::now();
        let min_duration = self
            .selection_state
            .pending_transfers
            .iter()
            .filter(|t| matches!(t.read, TransferRead::Reading(_)))
            .map(|t| t.expires_at)
            .chain(
                self.selection_state
                    .incr_transfers
                    .iter()
                    .map(|t| t.expires_at),
            )
            .chain(self.selection_state.clipboard.transfers.deadline())
            .chain(self.selection_state.primary.transfers.deadline())
            .min()
            .map(|time| time.saturating_duration_since(now));
        min_duration.map(|d| rustix::event::Timespec {
            tv_sec: d.as_secs() as _,
            tv_nsec: d.subsec_nanos() as _,
        })
    }
}
