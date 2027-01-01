//! Per-tab session machinery: PTY plumbing, OSC dispatching, AI-state tracking.

pub mod osc;
pub(crate) mod proc_watch;
pub mod program_status;
pub mod pty;
#[allow(clippy::module_inception)]
pub mod session;
pub mod tracker;

pub use session::{BellListener, PtySession, SessionEvent, SessionTerm, TabId, TabLabel};
