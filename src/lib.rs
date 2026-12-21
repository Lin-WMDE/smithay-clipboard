//! Smithay Clipboard
//!
//! Provides access to the Wayland clipboard for gui applications. The user
//! should have surface around.

#![deny(clippy::all, clippy::if_not_else, clippy::enum_glob_use)]
use std::borrow::Cow;
use std::ffi::c_void;
use std::io::Result;
use std::sync::mpsc::{self, RecvTimeoutError};

use sctk::reexports::calloop::channel::{self, Sender};
use sctk::reexports::client::backend::Backend;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::Connection;

#[cfg(feature = "dnd")]
pub mod dnd;
pub mod mime;
mod state;
pub mod text;
mod worker;

use mime::{AllowedMimeTypes, AsMimeTypes, MimeType};
use state::Target;
use text::Text;

pub type SimpleClipboard = Clipboard<WlSurface>;

/// Access to a Wayland clipboard.
pub struct Clipboard<T> {
    request_sender: Sender<worker::Command<T>>,
    clipboard_thread: Option<std::thread::JoinHandle<()>>,
    connection: Connection,
}

impl<T: 'static + Send + Clone> Clipboard<T> {
    /// Creates new clipboard which will be running on its own thread with its
    /// own event queue to handle clipboard requests.
    ///
    /// # Safety
    ///
    /// `display` must be a valid `*mut wl_display` pointer, and it must remain
    /// valid for as long as `Clipboard` object is alive.
    pub unsafe fn new(display: *mut c_void) -> Self {
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let connection = Connection::from_backend(backend);

        // Create channel to send data to clipboard thread. Each load brings its own channel
        // for the reply.
        let (request_sender, rx_chan) = channel::channel();

        let name = String::from("smithay-clipboard");
        let clipboard_thread = worker::spawn(name, connection.clone(), rx_chan);

        Self { request_sender, clipboard_thread, connection }
    }

    /// Load custom clipboard data.
    ///
    /// Load the requested type from a clipboard on the last observed seat.
    pub fn load<D: AllowedMimeTypes + 'static>(&self) -> Result<D> {
        self.load_inner(Target::Clipboard, D::allowed())
    }

    /// Load clipboard data.
    ///
    /// Loads content from a clipboard on a last observed seat.
    pub fn load_text(&self) -> Result<String> {
        self.load::<Text>().map(|t| t.0)
    }

    /// Load custom primary clipboard data.
    ///
    /// Load the requested type from a primary clipboard on the last observed
    /// seat.
    pub fn load_primary<D: AllowedMimeTypes + 'static>(&self) -> Result<D> {
        self.load_inner(Target::Primary, D::allowed())
    }

    /// Load primary clipboard data.
    ///
    /// Loads content from a  primary clipboard on a last observed seat.
    pub fn load_primary_text(&self) -> Result<String> {
        self.load_primary::<Text>().map(|t| t.0)
    }

    /// Load clipboard data for sepecific mime types.
    ///
    /// Loads content from a  primary clipboard on a last observed seat.
    pub fn load_mime<D: TryFrom<(Vec<u8>, MimeType)>>(
        &self,
        allowed: impl Into<Cow<'static, [MimeType]>>,
    ) -> Result<D> {
        self.load_inner(Target::Clipboard, allowed).and_then(|d| {
            D::try_from(d).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "Failed to load data of the requested type.",
                )
            })
        })
    }

    /// Load primary clipboard data for specific mime types.
    ///
    /// Loads content from a  primary clipboard on a last observed seat.
    pub fn load_primary_mime<D: TryFrom<(Vec<u8>, MimeType)>>(
        &self,
        allowed: impl Into<Cow<'static, [MimeType]>>,
    ) -> Result<D> {
        self.load_inner(Target::Primary, allowed).and_then(|d| {
            D::try_from(d).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "Failed to load data of the requested type.",
                )
            })
        })
    }

    /// Store custom data to a clipboard.
    ///
    /// Stores data of the provided type to a clipboard on a last observed seat.
    pub fn store<D: AsMimeTypes + Send + 'static>(&self, data: D) {
        self.store_inner(data, Target::Clipboard);
    }

    /// Store to a clipboard.
    ///
    /// Stores to a clipboard on a last observed seat.
    pub fn store_text<D: Into<String>>(&self, text: D) {
        self.store(Text(text.into()));
    }

    /// Store custom data to a primary clipboard.
    ///
    /// Stores data of the provided type to a primary clipboard on a last
    /// observed seat.
    pub fn store_primary<D: AsMimeTypes + Send + 'static>(&self, data: D) {
        self.store_inner(data, Target::Primary);
    }

    /// Store to a primary clipboard.
    ///
    /// Stores to a primary clipboard on a last observed seat.
    pub fn store_primary_text<D: Into<String>>(&self, text: D) {
        self.store_primary(Text(text.into()));
    }

    /// The mime types the clipboard offers, without reading any data.
    ///
    /// Answered from the offer the compositor sent, so it does not wait on the owner of the
    /// selection: the way to tell whether something can be pasted.
    pub fn mime_types(&self) -> Result<Vec<String>> {
        self.mime_types_inner(Target::Clipboard)
    }

    /// The mime types the primary clipboard offers, without reading any data.
    pub fn primary_mime_types(&self) -> Result<Vec<String>> {
        self.mime_types_inner(Target::Primary)
    }

    fn mime_types_inner(&self, target: Target) -> Result<Vec<String>> {
        let (reply, answer) = mpsc::channel();
        let _ = self.request_sender.send(worker::Command::MimeTypes(target, reply));
        match answer.recv_timeout(state::LOAD_TIMEOUT) {
            Ok(res) => res,
            Err(RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the clipboard worker did not answer",
            )),
            Err(RecvTimeoutError::Disconnected) => {
                Err(std::io::Error::new(std::io::ErrorKind::Other, "clipboard is dead."))
            },
        }
    }

    fn load_inner<D: TryFrom<(Vec<u8>, MimeType)> + 'static>(
        &self,
        target: Target,
        allowed: impl Into<Cow<'static, [MimeType]>>,
    ) -> Result<D> {
        let (reply, answer) = mpsc::channel();
        let _ = self.request_sender.send(worker::Command::Load(allowed.into(), target, reply));

        // The worker gives up on the owner of the selection after LOAD_TIMEOUT; the margin
        // covers the worker reaching the request.
        match answer.recv_timeout(state::LOAD_TIMEOUT + std::time::Duration::from_millis(500)) {
            Ok(res) => res.and_then(|(data, mime)| {
                D::try_from((data, mime)).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::Other,
                        "Failed to load data of the requested type.",
                    )
                })
            }),
            Err(RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the owner of the selection did not send the data",
            )),
            // The clipboard thread is dead, however we shouldn't crash downstream,
            // so propogating an error.
            Err(RecvTimeoutError::Disconnected) => {
                Err(std::io::Error::new(std::io::ErrorKind::Other, "clipboard is dead."))
            },
        }
    }

    fn store_inner<D: AsMimeTypes + Send + 'static>(&self, data: D, target: Target) {
        let request = worker::Command::Store(Box::new(data), target);
        let _ = self.request_sender.send(request);
    }
}

impl<T> Drop for Clipboard<T> {
    fn drop(&mut self) {
        // Shutdown smithay-clipboard.
        let _ = self.request_sender.send(worker::Command::Exit);
        if let Some(clipboard_thread) = self.clipboard_thread.take() {
            let _ = clipboard_thread.join();
        }
    }
}
