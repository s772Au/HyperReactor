//! Translate Linux Ctrl-C into the same graceful request as a console stop.
use super::Signals;
use rustix::{process::getpgrp, termios::tcgetpgrp};
use signal_hook::{consts::SIGINT, iterator};
use std::{fs::File, io, os::unix::process::CommandExt, process::Command, sync::Arc, thread};

pub(super) struct Listener {
    handle: iterator::Handle,
    worker: Option<thread::JoinHandle<()>>,
}

impl Listener {
    pub(super) fn install(requests: Arc<Signals>, device: &mut Command) -> io::Result<Self> {
        let mut interrupts = iterator::Signals::new([SIGINT])?;
        let handle = interrupts.handle();
        // Locking the host and waking a waiter must happen on a normal thread,
        // never inside the asynchronous signal handler.
        let worker = thread::Builder::new()
            .name("hr-sigint".into())
            .spawn(move || {
                for _ in interrupts.forever() {
                    requests.graceful();
                }
            })?;

        // Ctrl-C targets every member of the terminal's foreground group.
        // Keep the adapter alive to acknowledge release and bye. Leave groups
        // created by non-interactive supervisors and test runners intact.
        if let Ok(tty) = File::open("/dev/tty")
            && tcgetpgrp(&tty) == Ok(getpgrp())
        {
            device.process_group(0);
        }

        Ok(Self {
            handle,
            worker: Some(worker),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
