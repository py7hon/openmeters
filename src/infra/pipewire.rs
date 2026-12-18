// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Maika Namuo

//! Threaded PipeWire capture with ordered audio delivery.

mod graph;
mod policy;
mod runtime;
mod stream;

#[cfg(test)]
mod live_tests;

use crate::domain::routing::CaptureConfig;
use crate::infra::capture::{Command, PublicState};
use crate::infra::transport::CaptureWriter;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;

#[cfg(test)]
use crate::infra::capture::AudioBackend;

type DynError = Box<dyn std::error::Error + Send + Sync>;

pub(crate) fn spawn(
    config: CaptureConfig,
    writer: CaptureWriter,
    public: Arc<PublicState>,
    commands: mpsc::Receiver<Command>,
    socket: Option<PathBuf>,
) -> io::Result<thread::JoinHandle<()>> {
    let initial = policy::plan(&Default::default(), &config, None);
    writer.publish_layout(initial.stream.layout);
    thread::Builder::new()
        .name("openmeters-pipewire".into())
        .spawn(move || runtime::run(commands, config, writer, public, socket))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::transport::CapturedSpan;
    use std::time::Instant;

    #[test]
    fn unavailable_socket_faults_and_stops_cleanly() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut backend, control, mut audio) = AudioBackend::start_with_socket(
            CaptureConfig::default(),
            Some(runtime.path().join("missing")),
        )
        .unwrap();
        let (mut reset, mut seeded) = (false, false);
        live_tests::wait_for("the backend to fault and seed silence", || {
            audio.drain(Instant::now(), |span| match span {
                CapturedSpan::Reset => reset = true,
                CapturedSpan::Silence { format, .. } => seeded |= format.channels() == 8,
                CapturedSpan::Pcm { .. } => {}
            });
            (reset && seeded).then_some(())
        });
        assert!(!control.is_alive());
        backend.shutdown();
    }
}
