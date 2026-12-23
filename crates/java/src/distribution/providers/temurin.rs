// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! Adoptium Temurin distribution provider.

use crate::errors::DistributionResult;
use lighty_core::system::{Architecture, OS};

/// Builds Adoptium Temurin download URL.
pub fn build_temurin_url(version: &u8, arch: Architecture) -> DistributionResult<String> {
    let os_name = OS.get_adoptium_name()?;
    let arch = arch.get_simple_name()?;

    Ok(format!(
        "https://api.adoptium.net/v3/binary/latest/{}/ga/{}/{}/jre/hotspot/normal/eclipse?project=jdk",
        version, os_name, arch
    ))

}
