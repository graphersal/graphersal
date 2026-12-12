//! The disconnect extension point: a host that can see its client leave (a hyper service
//! future dropped) hands the core a [`Disconnect`] on the request, and signals it when the
//! client is gone; every run the request started is cancelled then.

use std::sync::{Arc, Mutex, MutexGuard};

use graphersal::exec::CancelToken;

#[derive(Default)]
struct State {
    fired: bool,
    attached: Vec<CancelToken>,
}

/// A cheap clonable signal of the host: the client of one request is gone
/// ([`crate::Request::with_disconnect`]). Not covered by the compatibility policy.
///
/// The core attaches the [`CancelToken`] of every run the request starts (a query, a layout
/// slice, an MCP tool call), queued or running, reads and writes alike. [`Self::signal`]
/// cancels them: a run that waits stops when it starts, a running one at its next check, and a
/// write rolls back like any cancelled run (answer `6001`). A run attached after the signal is
/// cancelled at once, so a signal fired before the run registers is not lost. A signal after
/// the commit changes nothing. Signalling twice is harmless.
#[derive(Clone, Default)]
pub struct Disconnect {
    state: Arc<Mutex<State>>,
}

impl Disconnect {
    /// A signal that has not fired.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The client is gone: cancels every attached run, and every run attached later.
    pub fn signal(&self) {
        let tokens = {
            let mut state = self.lock();
            state.fired = true;
            std::mem::take(&mut state.attached)
        };
        for token in tokens {
            token.cancel();
        }
    }

    /// Whether [`Self::signal`] was called.
    pub fn is_signalled(&self) -> bool {
        self.lock().fired
    }

    /// Ties `token` to this signal: cancelled by [`Self::signal`], at once when it has fired.
    /// The core calls it for every run of the request; a host's own route may too.
    pub fn attach(&self, token: &CancelToken) {
        let mut state = self.lock();
        if state.fired {
            drop(state);
            token.cancel();
            return;
        }
        state.attached.push(token.clone());
    }
}

impl std::fmt::Debug for Disconnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Disconnect")
            .field("signalled", &self.is_signalled())
            .finish()
    }
}
