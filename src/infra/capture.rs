// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Maika Namuo

//! Platform-neutral audio capture interface.
//!
//! The platform backend (PipeWire on Linux, a silence stub elsewhere for
//! now) runs on its own thread and feeds ordered audio through the shared
//! transport; everything above this module only sees [`CaptureControl`]
//! and [`AudioReader`].

use super::transport;
use crate::domain::routing::{CaptureConfig, StreamIdentity};
use crate::util::{Notifier, unpoison};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::thread;
use tracing::{error, info};

pub use super::transport::{AudioReader, CapturedSpan};

#[cfg(test)]
pub(crate) fn test_audio_reader() -> AudioReader {
    transport::channel().1
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationView {
    pub identity: StreamIdentity,
    pub label: Arc<str>,
    pub active: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureView {
    pub sample_rate: Option<crate::dsp::SampleRate>,
    pub applications: Vec<ApplicationView>,
    pub devices: Vec<Arc<str>>,
    pub default_sink: Option<Arc<str>>,
    pub selected_device: Option<Arc<str>>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum Command {
    Configure(CaptureConfig),
    Shutdown,
}

#[derive(Default)]
pub(crate) struct PublicState {
    alive: AtomicBool,
    view: RwLock<Arc<CaptureView>>,
    changes: Notifier,
}

impl PublicState {
    pub(crate) fn set_alive(&self, alive: bool) {
        if self.alive.swap(alive, Ordering::AcqRel) != alive {
            self.changes.notify();
        }
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub(crate) fn publish(&self, view: CaptureView) {
        let mut current = unpoison(self.view.write());
        if **current != view {
            *current = Arc::new(view);
            self.changes.notify();
        }
    }

    pub(crate) fn view(&self) -> Arc<CaptureView> {
        unpoison(self.view.read()).clone()
    }
}

#[derive(Clone)]
pub struct CaptureControl {
    commands: mpsc::Sender<Command>,
    public: Arc<PublicState>,
}

impl CaptureControl {
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn for_test() -> Self {
        Self {
            commands: mpsc::channel().0,
            public: Arc::default(),
        }
    }

    pub fn configure(&self, config: CaptureConfig) -> bool {
        self.commands.send(Command::Configure(config)).is_ok()
    }

    pub fn view(&self) -> Arc<CaptureView> {
        self.public.view()
    }

    pub fn is_alive(&self) -> bool {
        self.public.is_alive()
    }

    pub fn changes(&self) -> Notifier {
        self.public.changes.clone()
    }
}

pub struct AudioBackend {
    commands: mpsc::Sender<Command>,
    thread: Option<thread::JoinHandle<()>>,
}

impl AudioBackend {
    pub fn start(config: CaptureConfig) -> io::Result<(Self, CaptureControl, AudioReader)> {
        Self::start_with_socket(config, None)
    }

    pub(crate) fn start_with_socket(
        config: CaptureConfig,
        socket: Option<PathBuf>,
    ) -> io::Result<(Self, CaptureControl, AudioReader)> {
        let (writer, audio) = transport::channel();
        let (commands, receiver) = mpsc::channel();
        let public = Arc::new(PublicState::default());
        let control = CaptureControl {
            commands: commands.clone(),
            public: Arc::clone(&public),
        };
        let thread = super::platform::spawn(config, writer, public, receiver, socket)?;

        Ok((
            Self {
                commands,
                thread: Some(thread),
            },
            control,
            audio,
        ))
    }

    pub fn shutdown(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        let _ = self.commands.send(Command::Shutdown);
        if thread.join().is_err() {
            error!("[capture] backend thread panicked");
        }
        info!("[capture] backend stopped");
    }
}

impl Drop for AudioBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_and_liveness_notify_only_on_change() {
        let state = PublicState::default();
        let notified = || state.changes.receiver().try_recv().is_ok();
        let initial = state.view();
        state.publish(CaptureView::default());
        assert!(Arc::ptr_eq(&initial, &state.view()));
        assert!(!notified());
        state.publish(CaptureView {
            default_sink: Some("sink".into()),
            ..Default::default()
        });
        let changed = state.view();
        assert!(!Arc::ptr_eq(&initial, &changed));
        assert!(notified());
        state.publish((*changed).clone());
        assert!(Arc::ptr_eq(&changed, &state.view()));
        for (alive, change) in [(true, true), (true, false), (false, true)] {
            state.set_alive(alive);
            assert_eq!(notified(), change);
        }
    }
}
