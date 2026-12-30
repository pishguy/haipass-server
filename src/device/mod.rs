//! Device identity material shared with the HaioGate control plane.
//!
//! The desktop app keeps the private key in the OS keyring. The server binary
//! stores it in a 0600 file inside the configured state directory instead.

pub mod csr;
pub mod identity;

pub use csr::GeneratedIdentity;
pub use identity::{DeviceCertificate, DeviceMaterial};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceError {
    pub code: &'static str,
    pub message: String,
}

impl DeviceError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn identity_missing() -> Self {
        Self::new(
            "device_identity_missing",
            "شناسه دستگاه معتبر نیست. دستگاه را دوباره ثبت کنید.",
        )
    }

    pub fn certificate_invalid() -> Self {
        Self::new("device_certificate_invalid", "گواهی دستگاه معتبر نیست.")
    }

    pub fn crypto(message: impl Into<String>) -> Self {
        Self::new("device_crypto_failed", message)
    }

    pub fn storage(message: impl Into<String>) -> Self {
        Self::new("device_storage_failed", message)
    }
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for DeviceError {}
