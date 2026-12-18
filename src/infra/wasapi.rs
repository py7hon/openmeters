// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Maika Namuo

//! WASAPI loopback capture backend for Windows.
//!
//! Captures the mix of a render endpoint (the default output, or the
//! device selected in settings) in shared mode, converted to interleaved
//! float32 at the device's own rate and channel layout. Applications
//! mode maps to the default output for now: Windows mixes every app
//! into that endpoint, so the meter sees all of them, but the
//! per-application disable list has no effect yet.

use super::capture::{CaptureView, Command, PublicState};
use super::transport::{CaptureWriter, StreamStatus, pcm_chunk};
use crate::domain::routing::{CaptureConfig, CaptureMode};
use crate::dsp::{AudioFormat, ChannelPosition, MAX_AUDIO_CHANNELS, SampleRate};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

const POLL_INTERVAL: Duration = Duration::from_millis(5);
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
// Loopback endpoints can stop delivering packets entirely while nothing
// is playing; fill gaps past this with silence so the timeline the
// visuals scroll on keeps moving at real-time speed.
const SILENCE_GAP: Duration = Duration::from_millis(200);
const RETRY_MIN: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(8);

pub(crate) fn spawn(
    config: CaptureConfig,
    writer: CaptureWriter,
    public: Arc<PublicState>,
    commands: mpsc::Receiver<Command>,
    _socket: Option<PathBuf>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("openmeters-wasapi".into())
        .spawn(move || run(config, writer, public, commands))
}

enum SessionEnd {
    Shutdown,
    Restart(CaptureConfig),
    Failed(String),
}

fn run(
    mut config: CaptureConfig,
    mut writer: CaptureWriter,
    public: Arc<PublicState>,
    commands: mpsc::Receiver<Command>,
) {
    if let Err(err) = wasapi::initialize_mta().ok() {
        error!("[wasapi] COM initialization failed: {err}");
        return;
    }
    let mut retry_delay = RETRY_MIN;
    loop {
        match session(&config, &mut writer, &public, &commands) {
            SessionEnd::Shutdown => break,
            SessionEnd::Restart(next) => {
                config = next;
                retry_delay = RETRY_MIN;
            }
            SessionEnd::Failed(err) => {
                error!("[wasapi] capture failed: {err}");
                public.publish(CaptureView::default());
                public.set_alive(false);
                writer.disconnect();
                match wait_for_retry(&commands, &mut config, retry_delay) {
                    true => break,
                    false => retry_delay = (retry_delay * 2).min(RETRY_MAX),
                }
            }
        }
    }
    public.set_alive(false);
}

/// Waits out a retry delay, absorbing configuration changes.
/// Returns true when the backend should shut down.
fn wait_for_retry(
    commands: &mpsc::Receiver<Command>,
    config: &mut CaptureConfig,
    delay: Duration,
) -> bool {
    match commands.recv_timeout(delay) {
        Ok(Command::Configure(next)) => {
            *config = next;
            false
        }
        Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
        Err(mpsc::RecvTimeoutError::Timeout) => false,
    }
}

fn session(
    config: &CaptureConfig,
    writer: &mut CaptureWriter,
    public: &Arc<PublicState>,
    commands: &mpsc::Receiver<Command>,
) -> SessionEnd {
    let enumerator = match DeviceEnumerator::new() {
        Ok(enumerator) => enumerator,
        Err(err) => return SessionEnd::Failed(format!("device enumerator: {err}")),
    };
    let devices = render_devices(&enumerator);
    let default = enumerator.get_default_device(Direction::Render).ok();
    let default_name = default
        .as_ref()
        .and_then(|device| device.get_friendlyname().ok());
    let default_id = default.as_ref().and_then(|device| device.get_id().ok());

    let follow_default = config.mode == CaptureMode::Applications || config.device.is_none();
    let selected_name = if follow_default {
        default_name.clone()
    } else {
        config.device.as_deref().map(str::to_owned)
    };
    let device = match &selected_name {
        Some(name) if !follow_default => devices
            .iter()
            .find(|(device_name, _)| device_name == name)
            .and_then(|(_, id)| enumerator.get_device(id).ok())
            .or(default),
        _ => default,
    };
    let Some(device) = device else {
        return SessionEnd::Failed("no render device available".into());
    };
    let device_name = device
        .get_friendlyname()
        .unwrap_or_else(|_| "unknown device".into());
    let device_id = device.get_id().ok();

    let mut client = match device.get_iaudioclient() {
        Ok(client) => client,
        Err(err) => return SessionEnd::Failed(format!("audio client for {device_name}: {err}")),
    };
    let mix = match client.get_mixformat() {
        Ok(mix) => mix,
        Err(err) => return SessionEnd::Failed(format!("mix format for {device_name}: {err}")),
    };
    let channels = usize::from(mix.get_nchannels()).clamp(1, MAX_AUDIO_CHANNELS);
    let Some(rate) = SampleRate::new(mix.get_samplespersec()) else {
        return SessionEnd::Failed(format!(
            "unsupported sample rate {} on {device_name}",
            mix.get_samplespersec()
        ));
    };
    let mask = (channels == usize::from(mix.get_nchannels())).then(|| mix.get_dwchannelmask());
    let desired = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        rate.get() as usize,
        channels,
        mask,
    );
    let (default_period, _) = client.get_device_period().unwrap_or((100_000, 30_000));
    let mode = StreamMode::PollingShared {
        autoconvert: true,
        buffer_duration_hns: default_period * 2,
    };
    // A capture client on a render endpoint is WASAPI loopback.
    if let Err(err) = client.initialize_client(&desired, Direction::Capture, mode, None) {
        return SessionEnd::Failed(format!("initialize loopback on {device_name}: {err}"));
    }
    let capture = match client.get_audiocaptureclient() {
        Ok(capture) => capture,
        Err(err) => return SessionEnd::Failed(format!("capture client for {device_name}: {err}")),
    };
    if let Err(err) = client.start_stream() {
        return SessionEnd::Failed(format!("start stream on {device_name}: {err}"));
    }

    let format = audio_format(channels, rate, mask.unwrap_or(0));
    writer.set_format(format);
    writer.set_status(StreamStatus::Streaming);
    public.publish(CaptureView {
        sample_rate: Some(rate),
        applications: Vec::new(),
        devices: devices
            .iter()
            .map(|(name, _)| Arc::from(name.as_str()))
            .collect(),
        default_sink: default_name.map(Arc::from),
        selected_device: Some(Arc::from(device_name.as_str())),
    });
    public.set_alive(true);
    info!(
        "[wasapi] capturing {device_name} ({} ch, {} Hz)",
        channels,
        rate.get()
    );
    if config.mode == CaptureMode::Applications && !config.disabled_streams.is_empty() {
        warn!("[wasapi] per-application muting is not supported yet; capturing the full mix");
    }

    let frame_bytes = channels * size_of::<f32>();
    let mut buffer: Vec<u8> = Vec::new();
    let mut last_packet = Instant::now();
    let mut last_device_check = Instant::now();
    let end = 'capture: loop {
        loop {
            match commands.try_recv() {
                Ok(Command::Configure(next)) => {
                    if next.mode != config.mode || next.device != config.device {
                        break 'capture SessionEnd::Restart(next);
                    }
                }
                Ok(Command::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                    break 'capture SessionEnd::Shutdown;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }

        let mut received = false;
        loop {
            match capture.get_next_packet_size() {
                Ok(Some(frames)) if frames > 0 => {
                    buffer.resize(frames as usize * frame_bytes, 0);
                    match capture.read_from_device(&mut buffer) {
                        Ok((read, info)) if read > 0 => {
                            received = true;
                            if info.flags.silent {
                                writer.push_silence(u64::from(read));
                            } else {
                                let bytes = &buffer[..read as usize * frame_bytes];
                                if let Some(chunk) =
                                    pcm_chunk(bytes.len(), 0, bytes.len() as u32, frame_bytes)
                                {
                                    writer.push_pcm(bytes, &chunk);
                                }
                            }
                            if info.flags.data_discontinuity {
                                debug!("[wasapi] data discontinuity on {device_name}");
                            }
                        }
                        Ok(_) => break,
                        Err(err) => {
                            break 'capture SessionEnd::Failed(format!(
                                "read from {device_name}: {err}"
                            ));
                        }
                    }
                }
                Ok(_) => break,
                Err(err) => {
                    break 'capture SessionEnd::Failed(format!(
                        "packet size from {device_name}: {err}"
                    ));
                }
            }
        }
        if received {
            last_packet = Instant::now();
        } else {
            let gap = last_packet.elapsed();
            if gap > SILENCE_GAP {
                let frames = (gap - SILENCE_GAP).as_secs_f64() * f64::from(rate.get());
                writer.push_silence(frames as u64);
                last_packet = Instant::now() - SILENCE_GAP;
            }
            thread::sleep(POLL_INTERVAL);
        }

        if last_device_check.elapsed() >= DEVICE_CHECK_INTERVAL {
            last_device_check = Instant::now();
            if follow_default {
                let current_default = enumerator
                    .get_default_device(Direction::Render)
                    .ok()
                    .and_then(|device| device.get_id().ok());
                if current_default != default_id {
                    info!("[wasapi] default output changed; restarting capture");
                    break 'capture SessionEnd::Restart(config.clone());
                }
            } else if device_id
                .as_ref()
                .is_some_and(|id| enumerator.get_device(id).is_err())
            {
                break 'capture SessionEnd::Failed(format!("{device_name} disappeared"));
            }
        }
    };
    let _ = client.stop_stream();
    end
}

fn render_devices(enumerator: &DeviceEnumerator) -> Vec<(String, String)> {
    let Ok(collection) = enumerator.get_device_collection(Direction::Render) else {
        return Vec::new();
    };
    collection
        .into_iter()
        .filter_map(|device| {
            let device = device.ok()?;
            Some((device.get_friendlyname().ok()?, device.get_id().ok()?))
        })
        .collect()
}

fn audio_format(channels: usize, rate: SampleRate, mask: u32) -> AudioFormat {
    // SPEAKER_* bits in mask order.
    const POSITIONS: [(u32, ChannelPosition); 11] = [
        (0x1, ChannelPosition::FrontLeft),
        (0x2, ChannelPosition::FrontRight),
        (0x4, ChannelPosition::FrontCenter),
        (0x8, ChannelPosition::LowFrequency),
        (0x10, ChannelPosition::RearLeft),
        (0x20, ChannelPosition::RearRight),
        (0x40, ChannelPosition::FrontLeftCenter),
        (0x80, ChannelPosition::FrontRightCenter),
        (0x100, ChannelPosition::RearCenter),
        (0x200, ChannelPosition::SideLeft),
        (0x400, ChannelPosition::SideRight),
    ];
    let mut positions = [ChannelPosition::Unknown; MAX_AUDIO_CHANNELS];
    let mut count = 0;
    for (bit, position) in POSITIONS {
        if mask & bit != 0 && count < channels {
            positions[count] = position;
            count += 1;
        }
    }
    if count != channels {
        return AudioFormat::fallback(channels, rate);
    }
    ChannelPosition::resolve_surrounds(&mut positions[..channels]);
    AudioFormat::new(channels, rate, positions)
        .unwrap_or_else(|| AudioFormat::fallback(channels, rate))
}
