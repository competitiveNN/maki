//! Terminal input as a stream the event loop selects on together with its
//! channels. Nothing reads the terminal while the loop is not polling, which
//! is what lets an editor or a suspended shell own the tty.

use std::future::pending;
use std::io;
use std::time::Duration;

#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};

use crossterm::event::{self, Event, EventStream};
use futures::StreamExt;
use tracing::warn;

pub(crate) struct InputReader {
    /// `None` while paused, so no reader waits on the tty.
    stream: Option<EventStream>,
    #[cfg(unix)]
    tty: Option<OwnedFd>,
}

impl InputReader {
    /// Fails where the terminal cannot be watched, such as a piped stdin on
    /// macOS, which `EventStream::new` would panic on instead.
    pub(crate) fn new() -> io::Result<Self> {
        event::poll(Duration::ZERO)?;
        Ok(Self {
            stream: Some(EventStream::new()),
            #[cfg(unix)]
            tty: crate::tty_probe::controlling_tty(),
        })
    }

    /// The next event, or `None` once terminal input ends or fails. Never
    /// ready while paused.
    ///
    /// A revoked controlling terminal makes crossterm's reader spin on a
    /// zero-timeout `poll` that keeps reporting `POLLIN|POLLHUP`, so it
    /// would pin a core even though no byte can ever arrive. Bail out from
    /// here instead: the loop's own `terminal_gone()` check would also catch
    /// it, but only after the reader task has already been polling, and
    /// dropping the stream is what actually stops that thread.
    pub(crate) async fn next(&mut self) -> Option<Event> {
        // Check the terminal before touching the stream: borrowing the
        // stream first would conflict with the (non-consuming) tty check, and
        // dropping it below is what stops the spinning crossterm thread.
        if self.terminal_gone() {
            // Drop the spinning stream so its reader thread stops, and make
            // the next poll resume only after a fresh terminal exists. Without
            // this the crossterm thread keeps reading a dead tty forever.
            self.stream = None;
            return None;
        }
        let Some(stream) = self.stream.as_mut() else {
            return pending().await;
        };
        stream
            .next()
            .await?
            .inspect_err(|e| warn!(error = %e, "terminal input read failed"))
            .ok()
    }

    /// Non-consuming HUP/ERR check for a revoked controlling terminal.
    #[cfg(unix)]
    pub(crate) fn terminal_gone(&self) -> bool {
        let Some(tty) = self.tty.as_ref() else {
            return false;
        };
        fd_is_hung_up(tty)
    }

    #[cfg(not(unix))]
    pub(crate) fn terminal_gone(&self) -> bool {
        false
    }

    /// An event already waiting, without blocking: for coalescing a burst
    /// while one of its events is handled.
    pub(crate) fn try_next(&self) -> Option<Event> {
        matches!(event::poll(Duration::ZERO), Ok(true))
            .then(|| event::read().ok())
            .flatten()
    }

    /// Hands the tty to another process (editor, suspended shell): dropping
    /// the stream tells its reader to stop waiting on the terminal, and a
    /// fresh one takes over when the guard drops. The reader is signalled,
    /// not joined, so a key arriving in the microseconds before it stops is
    /// kept for after the resume rather than reaching the other process.
    pub(crate) fn pause(&mut self) -> PauseGuard<'_> {
        self.stream = None;
        PauseGuard(self)
    }

    /// Tests drive the loop through [`crate::event_loop::EventLoop::handle_ui_action`]
    /// instead of the terminal, so there is nothing to read.
    #[cfg(test)]
    pub(crate) fn headless() -> Self {
        Self {
            stream: None,
            #[cfg(unix)]
            tty: None,
        }
    }
}

pub(crate) struct PauseGuard<'a>(&'a mut InputReader);

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        self.0.stream = Some(EventStream::new());
    }
}

#[cfg(unix)]
fn fd_is_hung_up(fd: &impl AsFd) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    let zero = Timespec::try_from(Duration::ZERO).ok();
    let ready = poll(&mut fds, zero.as_ref()).is_ok_and(|n| n > 0);
    ready
        && fds[0]
            .revents()
            .intersects(PollFlags::HUP | PollFlags::ERR)
}

#[cfg(all(test, unix))]
mod tests {
    use super::fd_is_hung_up;
    use std::os::fd::{FromRawFd, OwnedFd};

    #[test]
    fn closed_pty_master_reports_slave_hangup() {
        let (mut master_raw, mut slave_raw) = (-1, -1);
        let rc = unsafe {
            libc::openpty(
                &mut master_raw,
                &mut slave_raw,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());

        let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };

        assert!(!fd_is_hung_up(&slave));
        drop(master);
        assert!(fd_is_hung_up(&slave));
    }

    /// Regression: a revoked controlling terminal must make `InputReader::next()`
    /// return `None` promptly instead of letting crossterm's reader spin on
    /// `POLLIN|POLLHUP`. The short-circuit is checked without constructing a
    /// second `EventStream` (crossterm keeps its reader in a process-wide
    /// static), so this drives the same fields `next()` inspects.
    #[tokio::test]
    async fn next_short_circuits_on_revoked_pty() {
        use super::InputReader;

        let (master_raw, slave_raw) = unsafe {
            let mut m = -1;
            let mut s = -1;
            let rc = libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            );
            assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
            (m, s)
        };
        let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };

        // Before revocation the tty is healthy.
        assert!(!fd_is_hung_up(&slave));

        // Revoke the master; the slave now reports HUP/ERR.
        drop(master);
        assert!(fd_is_hung_up(&slave));

        // A reader whose stream is absent and whose tty is gone must resolve
        // to `None` immediately, exactly as `next()` does before touching the
        // crossterm stream. This is the guard that stops the spin.
        let mut reader = InputReader {
            stream: None,
            tty: Some(slave),
        };
        assert!(reader.terminal_gone());

        let start = std::time::Instant::now();
        let got = tokio::time::timeout(std::time::Duration::from_secs(1), reader.next())
            .await
            .expect("next() must not block on a gone terminal");
        assert!(got.is_none());
        assert!(start.elapsed() < std::time::Duration::from_millis(200));
    }
}
