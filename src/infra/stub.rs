// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Maika Namuo

//! Silence-only capture backend for platforms without a real backend yet.
//!
//! It keeps the capture timeline advancing so the UI and visuals run
//! exactly as they do with live audio, just with nothing to meter. The
//! Windows WASAPI backend replaces this module.

use super::capture::{CaptureView, Command, PublicState};
use super::transport::{CaptureWriter, StreamStatus};
use crate::domain::routing::CaptureConfig;
use crate::dsp::{AudioFormat, ChannelLayout, SampleRate};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;
use tracing::info;

const TICK: Duration = Duration::from_millis(100);

pub(crate) fn spawn(
    _config: CaptureConfig,
    writer: CaptureWriter,
    public: Arc<PublicState>,
    commands: mpsc::Receiver<Command>,
    _socket: Option<PathBuf>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("openmeters-capture-stub".into())
        .spawn(move || run(writer, public, commands))
}

fn run(mut writer: CaptureWriter, public: Arc<PublicState>, commands: mpsc::Receiver<Command>) {
    let rate = SampleRate::DEFAULT;
    writer.set_format(AudioFormat::with_layout(ChannelLayout::STEREO, rate));
    writer.set_status(StreamStatus::Streaming);
    public.publish(CaptureView {
        sample_rate: Some(rate),
        ..Default::default()
    });
    public.set_alive(true);
    info!("[capture] stub backend running (silence only, no audio capture on this platform yet)");

    let frames_per_tick = u64::from(rate.get()) * TICK.as_millis() as u64 / 1_000;
    loop {
        match commands.recv_timeout(TICK) {
            Ok(Command::Configure(_)) => {}
            Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => writer.push_silence(frames_per_tick),
        }
    }
    public.set_alive(false);
}
