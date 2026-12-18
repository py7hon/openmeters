// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Maika Namuo

//! WASAPI loopback capture backend for Windows.
//!
//! Device mode captures the mix of a render endpoint (the default
//! output, or the device selected in settings) in shared mode,
//! converted to interleaved float32 at the device's own rate and
//! channel layout. Applications mode does the same while nothing is
//! muted; once the user disables an application it switches to
//! process-loopback clients for every still-enabled application and
//! mixes them here, so disabled applications never reach the meter.

use super::capture::{ApplicationView, CaptureView, Command, PublicState};
use super::transport::{CaptureWriter, StreamStatus, pcm_chunk};
use crate::domain::routing::{CaptureConfig, CaptureMode, StreamIdentity};
use crate::dsp::{AudioFormat, ChannelPosition, MAX_AUDIO_CHANNELS, SampleRate};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tracing::{debug, error, info, warn};
use wasapi::{
    AudioCaptureClient, AudioClient, Device, DeviceEnumerator, Direction, SampleType, SessionState,
    StreamMode, WaveFormat,
};

const POLL_INTERVAL: Duration = Duration::from_millis(2);
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
// Loopback endpoints can stop delivering packets entirely while nothing
// is playing; fill gaps past this with silence so the timeline the
// visuals scroll on keeps moving at real-time speed.
const SILENCE_GAP: Duration = Duration::from_millis(200);
const MIX_TICK: Duration = Duration::from_millis(5);
// Process-loopback packets arrive in bursts; prime the mixer queues
// with this much audio before starting the output clock so a late
// packet pads silence rarely instead of chopping the timeline.
const MIX_PRIME: Duration = Duration::from_millis(40);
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
    let mut system = System::new();
    let mut identities: HashMap<u32, (StreamIdentity, Arc<str>)> = HashMap::new();
    let mut retry_delay = RETRY_MIN;
    loop {
        match session(
            &config,
            &mut writer,
            &public,
            &commands,
            &mut system,
            &mut identities,
        ) {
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

#[derive(Clone, PartialEq, Eq)]
struct SessionInfo {
    pid: u32,
    identity: StreamIdentity,
    label: Arc<str>,
    active: bool,
}

fn list_sessions(
    device: &Device,
    system: &mut System,
    identities: &mut HashMap<u32, (StreamIdentity, Arc<str>)>,
) -> Vec<SessionInfo> {
    let Ok(manager) = device.get_iaudiosessionmanager() else {
        return Vec::new();
    };
    let Ok(sessions) = manager.get_audiosessionenumerator() else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for control in &sessions {
        let Ok(control) = control else { continue };
        let state = control.get_state().unwrap_or(SessionState::Expired);
        if state == SessionState::Expired {
            continue;
        }
        let pid = control.get_process_id().unwrap_or(0);
        let display = control.get_display_name().unwrap_or_default();
        let (identity, label) = identities
            .entry(pid)
            .or_insert_with(|| process_identity(system, pid, &display))
            .clone();
        result.push(SessionInfo {
            pid,
            identity,
            label,
            active: state == SessionState::Active,
        });
    }
    result
}

fn process_identity(system: &mut System, pid: u32, display: &str) -> (StreamIdentity, Arc<str>) {
    if pid == 0 {
        return (
            StreamIdentity(Arc::from("windows:system")),
            Arc::from("System sounds"),
        );
    }
    let sys_pid = Pid::from_u32(pid);
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[sys_pid]),
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
    );
    let exe_name = system
        .process(sys_pid)
        .and_then(|process| {
            process
                .exe()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .or_else(|| Some(process.name().to_string_lossy().into_owned()))
        })
        .filter(|name| !name.is_empty());
    match exe_name {
        Some(name) => {
            let label = if display.trim().is_empty() {
                name.trim_end_matches(".exe")
                    .trim_end_matches(".EXE")
                    .to_owned()
            } else {
                display.trim().to_owned()
            };
            (
                StreamIdentity(Arc::from(format!("windows:{}", name.to_lowercase()))),
                Arc::from(label.as_str()),
            )
        }
        None => (
            StreamIdentity(Arc::from(format!("windows:pid:{pid}"))),
            Arc::from(
                if display.trim().is_empty() {
                    format!("Process {pid}")
                } else {
                    display.trim().to_owned()
                }
                .as_str(),
            ),
        ),
    }
}

fn application_views(sessions: &[SessionInfo]) -> Vec<ApplicationView> {
    let mut grouped: BTreeMap<StreamIdentity, ApplicationView> = BTreeMap::new();
    for session in sessions {
        let entry = grouped
            .entry(session.identity.clone())
            .or_insert_with(|| ApplicationView {
                identity: session.identity.clone(),
                label: session.label.clone(),
                active: false,
            });
        entry.active |= session.active;
    }
    let mut views: Vec<_> = grouped.into_values().collect();
    views.sort_by_key(|a| a.label.to_lowercase());
    views
}

struct ProcessClient {
    pid: u32,
    client: AudioClient,
    capture: AudioCaptureClient,
    queue: VecDeque<f32>,
}

enum Source {
    Device {
        client: AudioClient,
        capture: AudioCaptureClient,
    },
    ProcessMix {
        clients: Vec<ProcessClient>,
    },
    Silence,
}

impl Source {
    fn stop(&mut self) {
        match self {
            Source::Device { client, .. } => {
                let _ = client.stop_stream();
            }
            Source::ProcessMix { clients } => {
                for client in clients {
                    let _ = client.client.stop_stream();
                }
            }
            Source::Silence => {}
        }
    }
}

fn session(
    config: &CaptureConfig,
    writer: &mut CaptureWriter,
    public: &Arc<PublicState>,
    commands: &mpsc::Receiver<Command>,
    system: &mut System,
    identities: &mut HashMap<u32, (StreamIdentity, Arc<str>)>,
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

    // The endpoint mix format drives rate/layout for every source kind.
    let (channels, rate, mask) = match device.get_iaudioclient().and_then(|client| {
        let mix = client.get_mixformat()?;
        Ok::<_, wasapi::WasapiError>((client, mix))
    }) {
        Ok((_, mix)) => {
            let channels = usize::from(mix.get_nchannels()).clamp(1, MAX_AUDIO_CHANNELS);
            let Some(rate) = SampleRate::new(mix.get_samplespersec()) else {
                return SessionEnd::Failed(format!(
                    "unsupported sample rate {} on {device_name}",
                    mix.get_samplespersec()
                ));
            };
            let mask =
                (channels == usize::from(mix.get_nchannels())).then(|| mix.get_dwchannelmask());
            (channels, rate, mask)
        }
        Err(err) => {
            return SessionEnd::Failed(format!("mix format for {device_name}: {err}"));
        }
    };

    let sessions = list_sessions(&device, system, identities);
    let per_app = config.mode == CaptureMode::Applications && !config.disabled_streams.is_empty();
    let enabled_pids: BTreeSet<u32> = sessions
        .iter()
        .filter(|session| session.pid != 0 && !config.disabled_streams.contains(&session.identity))
        .map(|session| session.pid)
        .collect();

    let mut source = if per_app {
        if enabled_pids.is_empty() {
            info!("[wasapi] every application is disabled; capturing silence");
            Source::Silence
        } else {
            match process_mix(&enabled_pids, channels, rate, mask) {
                Ok(clients) => {
                    info!(
                        "[wasapi] capturing {} application process(es) on {device_name} ({} ch, {} Hz)",
                        clients.len(),
                        channels,
                        rate.get()
                    );
                    Source::ProcessMix { clients }
                }
                Err(err) => return SessionEnd::Failed(err),
            }
        }
    } else {
        match device_loopback(&device, &device_name, channels, rate, mask) {
            Ok((client, capture)) => {
                info!(
                    "[wasapi] capturing {device_name} ({} ch, {} Hz)",
                    channels,
                    rate.get()
                );
                Source::Device { client, capture }
            }
            Err(err) => return SessionEnd::Failed(err),
        }
    };

    let format = audio_format(channels, rate, mask.unwrap_or(0));
    writer.set_format(format);
    writer.set_status(StreamStatus::Streaming);
    let mut view = CaptureView {
        sample_rate: Some(rate),
        applications: application_views(&sessions),
        devices: devices
            .iter()
            .map(|(name, _)| Arc::from(name.as_str()))
            .collect(),
        default_sink: default_name.map(Arc::from),
        selected_device: Some(Arc::from(device_name.as_str())),
    };
    public.publish(view.clone());
    public.set_alive(true);

    let frame_bytes = channels * size_of::<f32>();
    let mut buffer: Vec<u8> = Vec::new();
    let mut mix_buffer: Vec<f32> = Vec::new();
    let mut last_packet = Instant::now();
    let mut last_mix = Instant::now();
    let mut mix_primed = false;
    let mix_started = Instant::now();
    let mut mix_accumulator = 0.0f64;
    let mut last_device_check = Instant::now();
    let end = 'capture: loop {
        loop {
            match commands.try_recv() {
                Ok(Command::Configure(next)) => {
                    if next.mode != config.mode
                        || next.device != config.device
                        || next.disabled_streams != config.disabled_streams
                    {
                        break 'capture SessionEnd::Restart(next);
                    }
                }
                Ok(Command::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                    break 'capture SessionEnd::Shutdown;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }

        match &mut source {
            Source::Device { capture, .. } => {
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
                                        if let Some(chunk) = pcm_chunk(
                                            bytes.len(),
                                            0,
                                            bytes.len() as u32,
                                            frame_bytes,
                                        ) {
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
                    fill_silence_gap(writer, rate, &mut last_packet);
                    thread::sleep(POLL_INTERVAL);
                }
            }
            Source::ProcessMix { clients } => {
                for client in clients.iter_mut() {
                    loop {
                        match client.capture.get_next_packet_size() {
                            Ok(Some(frames)) if frames > 0 => {
                                buffer.resize(frames as usize * frame_bytes, 0);
                                match client.capture.read_from_device(&mut buffer) {
                                    Ok((read, info)) if read > 0 => {
                                        let samples = read as usize * channels;
                                        if info.flags.silent {
                                            client.queue.extend(std::iter::repeat_n(0.0, samples));
                                        } else {
                                            client.queue.extend(
                                                buffer[..samples * size_of::<f32>()]
                                                    .as_chunks::<{ size_of::<f32>() }>()
                                                    .0
                                                    .iter()
                                                    .map(|bytes| f32::from_le_bytes(*bytes)),
                                            );
                                        }
                                        // Drop stale audio past one second so a
                                        // stalled client cannot build up latency.
                                        let cap = rate.get() as usize * channels;
                                        if client.queue.len() > cap {
                                            client.queue.drain(..client.queue.len() - cap);
                                        }
                                    }
                                    Ok(_) => break,
                                    Err(err) => {
                                        warn!(
                                            "[wasapi] read from process {} failed: {err}",
                                            client.pid
                                        );
                                        break;
                                    }
                                }
                            }
                            Ok(_) => break,
                            Err(_) => break,
                        }
                    }
                }
                if !mix_primed {
                    let prime_samples = (MIX_PRIME.as_secs_f64()
                        * f64::from(rate.get())
                        * channels as f64) as usize;
                    if clients
                        .iter()
                        .all(|client| client.queue.len() >= prime_samples)
                        || mix_started.elapsed() > Duration::from_millis(500)
                    {
                        mix_primed = true;
                        last_mix = Instant::now();
                        mix_accumulator = 0.0;
                    }
                }
                if mix_primed && last_mix.elapsed() >= MIX_TICK {
                    mix_accumulator += last_mix.elapsed().as_secs_f64() * f64::from(rate.get());
                    last_mix = Instant::now();
                    let frames = (mix_accumulator as usize).min(rate.get() as usize / 20);
                    mix_accumulator = if frames >= rate.get() as usize / 20 {
                        0.0
                    } else {
                        mix_accumulator - frames as f64
                    };
                    if frames > 0 {
                        mix_buffer.clear();
                        mix_buffer.resize(frames * channels, 0.0);
                        for client in clients.iter_mut() {
                            let take = (frames * channels).min(client.queue.len());
                            for (slot, sample) in
                                mix_buffer.iter_mut().zip(client.queue.drain(..take))
                            {
                                *slot += sample;
                            }
                        }
                        let bytes = bytemuck::cast_slice(&mix_buffer);
                        if let Some(chunk) =
                            pcm_chunk(bytes.len(), 0, bytes.len() as u32, frame_bytes)
                        {
                            writer.push_pcm(bytes, &chunk);
                        }
                    }
                }
                thread::sleep(POLL_INTERVAL);
            }
            Source::Silence => {
                fill_silence_gap(writer, rate, &mut last_packet);
                thread::sleep(POLL_INTERVAL);
            }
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

            // Keep the application list live, and restart the process
            // mix when the set of enabled processes changes.
            let sessions = list_sessions(&device, system, identities);
            let applications = application_views(&sessions);
            if applications != view.applications {
                view.applications = applications;
                public.publish(view.clone());
            }
            if per_app {
                let current_enabled: BTreeSet<u32> = sessions
                    .iter()
                    .filter(|session| {
                        session.pid != 0 && !config.disabled_streams.contains(&session.identity)
                    })
                    .map(|session| session.pid)
                    .collect();
                if current_enabled != enabled_pids {
                    info!("[wasapi] enabled applications changed; restarting capture");
                    break 'capture SessionEnd::Restart(config.clone());
                }
            }
        }
    };
    source.stop();
    end
}

fn fill_silence_gap(writer: &mut CaptureWriter, rate: SampleRate, last_packet: &mut Instant) {
    let gap = last_packet.elapsed();
    if gap > SILENCE_GAP {
        let frames = (gap - SILENCE_GAP).as_secs_f64() * f64::from(rate.get());
        writer.push_silence(frames as u64);
        *last_packet = Instant::now() - SILENCE_GAP;
    }
}

fn device_loopback(
    device: &Device,
    device_name: &str,
    channels: usize,
    rate: SampleRate,
    mask: Option<u32>,
) -> Result<(AudioClient, AudioCaptureClient), String> {
    let mut client = device
        .get_iaudioclient()
        .map_err(|err| format!("audio client for {device_name}: {err}"))?;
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
        buffer_duration_hns: default_period,
    };
    // A capture client on a render endpoint is WASAPI loopback.
    client
        .initialize_client(&desired, Direction::Capture, mode, None)
        .map_err(|err| format!("initialize loopback on {device_name}: {err}"))?;
    let capture = client
        .get_audiocaptureclient()
        .map_err(|err| format!("capture client for {device_name}: {err}"))?;
    client
        .start_stream()
        .map_err(|err| format!("start stream on {device_name}: {err}"))?;
    Ok((client, capture))
}

fn process_mix(
    pids: &BTreeSet<u32>,
    channels: usize,
    rate: SampleRate,
    mask: Option<u32>,
) -> Result<Vec<ProcessClient>, String> {
    let desired = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        rate.get() as usize,
        channels,
        mask,
    );
    let mut clients = Vec::new();
    for &pid in pids {
        let opened = (|| -> Result<ProcessClient, wasapi::WasapiError> {
            let mut client = AudioClient::new_application_loopback_client(pid, true)?;
            let mode = StreamMode::PollingShared {
                autoconvert: true,
                buffer_duration_hns: 100_000,
            };
            client.initialize_client(&desired, Direction::Capture, mode, None)?;
            let capture = client.get_audiocaptureclient()?;
            client.start_stream()?;
            Ok(ProcessClient {
                pid,
                client,
                capture,
                queue: VecDeque::new(),
            })
        })();
        match opened {
            Ok(client) => clients.push(client),
            Err(err) => warn!("[wasapi] process loopback for pid {pid} failed: {err}"),
        }
    }
    if clients.is_empty() {
        return Err("no application process could be captured".into());
    }
    Ok(clients)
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
