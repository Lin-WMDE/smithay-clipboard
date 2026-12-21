use std::borrow::Cow;
use std::io::{Error, ErrorKind, Result};
use std::marker::PhantomData;
use std::sync::mpsc::Sender;

use sctk::reexports::calloop::channel::Channel;
use sctk::reexports::calloop::{channel, EventLoop};
use sctk::reexports::calloop_wayland_source::WaylandSource;
use sctk::reexports::client::globals::registry_queue_init;
use sctk::reexports::client::Connection;

use crate::dnd::DndRequest;
use crate::mime::{AsMimeTypes, MimeType};
use crate::state::{State, Target};

/// Spawn a clipboard worker, which dispatches its own `EventQueue` and handles
/// clipboard requests.
pub fn spawn<T: 'static + Send + Clone>(
    name: String,
    display: Connection,
    rx_chan: Channel<Command<T>>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            worker_impl(display, rx_chan);
        })
        .ok()
}

/// Where the worker sends the result of one load.
pub type LoadReply = Sender<Result<(Vec<u8>, MimeType)>>;

/// Clipboard worker thread command.
pub enum Command<T> {
    /// Loads data for the first available mime type in the provided list. Each request
    /// carries its own reply channel, so an answer that comes after the caller gave up
    /// cannot reach the next caller.
    Load(Cow<'static, [MimeType]>, Target, LoadReply),
    /// Lists the mime types the selection offers, without reading any data.
    MimeTypes(Target, Sender<Result<Vec<String>>>),
    /// Store Data with the given mime types.
    Store(Box<dyn AsMimeTypes + Send>, Target),
    #[cfg(feature = "dnd")]
    /// Init DnD
    DndRequest(DndRequest<T>),
    /// Shutdown the worker.
    Exit,
    /// Phantom data
    Phantom(PhantomData<T>),
}

/// Handle clipboard requests.
fn worker_impl<T: 'static + Clone>(connection: Connection, rx_chan: Channel<Command<T>>) {
    let (globals, event_queue) = match registry_queue_init(&connection) {
        Ok(data) => data,
        Err(_) => return,
    };

    let mut event_loop = EventLoop::<State<T>>::try_new().unwrap();
    let loop_handle = event_loop.handle();

    let mut state = match State::new(&globals, &event_queue.handle(), loop_handle.clone()) {
        Some(state) => state,
        None => return,
    };

    loop_handle
        .insert_source(rx_chan, |event, _, state| {
            if let channel::Event::Msg(event) = event {
                match event {
                    Command::Exit => state.exit = true,
                    Command::Store(data, target) => {
                        state.store_selection(target, data);
                    },
                    Command::Load(mime_types, target, reply) if state.supports(target) => {
                        if let Err(err) = state.load(target, &mime_types, reply.clone()) {
                            let _ = reply.send(Err(err));
                        }
                    },
                    Command::Load(_, _, reply) => {
                        let _ = reply.send(Err(Error::new(
                            ErrorKind::Other,
                            "requested selection is not supported",
                        )));
                    },
                    Command::MimeTypes(target, reply) if state.supports(target) => {
                        let _ = reply.send(state.offered_mime_types(target));
                    },
                    Command::MimeTypes(_, reply) => {
                        let _ = reply.send(Err(Error::new(
                            ErrorKind::Other,
                            "requested selection is not supported",
                        )));
                    },
                    #[cfg(feature = "dnd")]
                    Command::DndRequest(r) => {
                        state.handle_dnd_request(r);
                    },
                    Command::Phantom(_) => unreachable!(),
                }
            }
        })
        .unwrap();

    WaylandSource::new(connection, event_queue).insert(loop_handle).unwrap();

    loop {
        if event_loop.dispatch(None, &mut state).is_err() || state.exit {
            break;
        }
    }
}
