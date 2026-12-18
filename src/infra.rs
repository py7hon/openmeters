// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Maika Namuo

pub mod capture;
pub(crate) mod transport;

#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(not(target_os = "linux"))]
mod stub;

#[cfg(target_os = "linux")]
use pipewire as platform;
#[cfg(not(target_os = "linux"))]
use stub as platform;
