// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Maika Namuo

pub mod capture;
pub(crate) mod transport;

#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod stub;
#[cfg(target_os = "windows")]
mod wasapi;

#[cfg(target_os = "linux")]
use pipewire as platform;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
use stub as platform;
#[cfg(target_os = "windows")]
use wasapi as platform;
