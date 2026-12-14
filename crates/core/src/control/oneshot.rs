//! Dedicated `oneshot` (`flume::bounded(1)`) request/response primitives for the
//! control plane (delegation RPC, local Named Pipe, and future Peer RPC).
//!
//! Control replies MUST NEVER travel over the shared event stream (`CoreEventReceiver`).

use std::fmt;
use std::time::Duration;

use flume::{Receiver, RecvTimeoutError, Sender};

/// Single-use response sender backed by a `flume::bounded(1)` channel.
pub struct ControlOneshotSender<T> {
    tx: Sender<T>,
}

impl<T> fmt::Debug for ControlOneshotSender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlOneshotSender").finish_non_exhaustive()
    }
}

impl<T> ControlOneshotSender<T> {
    /// Delivers the single control response. Returns `Err(value)` if the caller dropped early.
    pub fn send(self, value: T) -> Result<(), T> {
        self.tx.send(value).map_err(|err| err.into_inner())
    }

    /// Returns `true` if the receiving caller is no longer waiting for a reply.
    pub fn is_closed(&self) -> bool {
        self.tx.is_disconnected()
    }
}

/// Error returned when awaiting a control `oneshot` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlOneshotRecvError {
    Timeout,
    Closed,
}

impl fmt::Display for ControlOneshotRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "control oneshot reply timed out"),
            Self::Closed => write!(f, "control oneshot sender dropped without replying"),
        }
    }
}

impl std::error::Error for ControlOneshotRecvError {}

/// Single-use response receiver backed by a `flume::bounded(1)` channel.
pub struct ControlOneshotReceiver<T> {
    rx: Receiver<T>,
}

impl<T> fmt::Debug for ControlOneshotReceiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlOneshotReceiver")
            .finish_non_exhaustive()
    }
}

impl<T> ControlOneshotReceiver<T> {
    /// Blocks until the reply arrives or the sender drops.
    pub fn recv(self) -> Result<T, ControlOneshotRecvError> {
        self.rx.recv().map_err(|_| ControlOneshotRecvError::Closed)
    }

    /// Blocks up to `timeout` waiting for the reply.
    pub fn recv_timeout(self, timeout: Duration) -> Result<T, ControlOneshotRecvError> {
        self.rx.recv_timeout(timeout).map_err(|err| match err {
            RecvTimeoutError::Timeout => ControlOneshotRecvError::Timeout,
            RecvTimeoutError::Disconnected => ControlOneshotRecvError::Closed,
        })
    }

    /// Awaits the reply asynchronously without blocking an executor thread.
    pub async fn recv_async(self) -> Result<T, ControlOneshotRecvError> {
        self.rx
            .recv_async()
            .await
            .map_err(|_| ControlOneshotRecvError::Closed)
    }
}

/// Creates a paired control-plane `oneshot` channel backed by `flume::bounded(1)`.
pub fn control_oneshot<T>() -> (ControlOneshotSender<T>, ControlOneshotReceiver<T>) {
    let (tx, rx) = flume::bounded(1);
    (ControlOneshotSender { tx }, ControlOneshotReceiver { rx })
}

/// Pairs an inbound control request with its dedicated `oneshot` reply channel.
pub struct ControlEnvelope<Req, Resp> {
    pub request: Req,
    pub reply_tx: ControlOneshotSender<Resp>,
}

impl<Req, Resp> ControlEnvelope<Req, Resp> {
    pub fn new(request: Req) -> (Self, ControlOneshotReceiver<Resp>) {
        let (reply_tx, reply_rx) = control_oneshot();
        (Self { request, reply_tx }, reply_rx)
    }

    pub fn respond(self, response: Resp) -> Result<(), Resp> {
        self.reply_tx.send(response)
    }
}
