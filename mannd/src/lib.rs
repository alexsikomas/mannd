//! # Core Networking Package Design
//!
//! Networking backend of the `mannd` application, entirely agnostic to the frontend.
//!
//! ## Privileges
//! Binaries within this crate are expected to be run with UID 0, i.e. root.
//!
//! ### Why root?
//! Before, it was expected to use `setcap` to add admin networking capabilities to the program. This caused issues when eventually moving to the general `wpa_supplicant` dbus service which required the root user to access it.
//!
//! To avoid users needing to edit the dbus security policy & fragmenting the backend between `iwd` and `wpa_supplicant` the backend binaries must be run as root.
//!
//! ### File Ownership
//! Because the daemon runs as root, it receives the UID it serves through `--target-uid`. User storage paths are opened component-by-component without following symlinks, and ownership changes apply to opened descriptors.
//!
//! ## Paths
//! Fail-fast approach, when an essential hardcoded path cannot be resolved panic.
//!
//!  | Name              | Type           | Location                                                                 |
//!  |-------------------|--------------- |--------------------------------------------------------------------------|
//!  | Unix Socket       | Hardcoded      | [`UNIX_SOCK_PATH`]                                                       |
//!  | WG Files          | Hardcoded (\*) | [`WG_DIR`](crate::wireguard::WG_DIR)                                     |
//!  | App Config        | Dynamic        | `$HOME/.config/mannd/settings.conf`                                      |
//!  | App State & Logs  | Configurable   | `storage.path` beneath the user's home, by default `$HOME/.local/state/mannd` |
//!
//! (\*) May become a field in the configuration file in the future
//!
//! There are other paths not hardcoded into this crate but instead from the installation script or from your package manager. These are the TUI at `/usr/local/bin/mannd`, the daemon at `/usr/local/libexec/mannd-socket` and the optional systemd unit at `/etc/systemd/system/mannd.service`.
//!
//! ## Error Handling
//! The majority of functions will return an [`crate::error::ManndError`], which is a wrapper around other errors with a few custom ones for `mannd`.
//!
//! There are occassions especially in binaries where you may see a `Box<dyn Error>`, this is likely because one of the error cases was a generic error. In general try to avoid dynamic dispatch unless it's unavoidable.
//!
//! It should be noted that the frontend also uses this error type.

use std::{
    ffi::{CStr, OsStr},
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    ptr,
};

use crate::{config::AppConfig, error::ManndError};

pub mod config;
pub mod controller;
pub mod error;
pub mod netlink;
mod safe_fs;
pub mod state;
pub mod store;
pub mod systemd;
pub mod utils;
pub mod wireguard;
pub mod wireless;

pub const UNIX_SOCK_PATH: &str = "/run/mannd.sock";

#[derive(Debug, Clone)]
pub struct RuntimeContext {
    pub uid: u32,
    pub home: PathBuf,
    pub storage: PathBuf,
}

impl RuntimeContext {
    pub fn load(uid: u32) -> Result<(Self, AppConfig), ManndError> {
        let home = uid_to_home(uid)?;
        let config = AppConfig::load(&home, uid)?;
        let ctx = Self {
            uid,
            storage: PathBuf::from(&config.storage.path),
            home,
        };
        Ok((ctx, config))
    }
}

/// Does not rely on user $HOME or any user supplied path, verfies directly
/// by querying the libc database for the given uid.
fn uid_to_home(uid: u32) -> Result<PathBuf, ManndError> {
    let mut buf_len = match unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) } {
        n if n > 0 => usize::try_from(n).unwrap_or(1024),
        _ => 1024,
    };

    loop {
        let mut pwd = MaybeUninit::<libc::passwd>::uninit();
        let mut buf = vec![0u8; buf_len];
        let mut result = ptr::null_mut();

        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };

        if rc == libc::ERANGE {
            buf_len = buf_len.saturating_mul(2);
            if buf_len > 1024 * 1024 {
                return Err(ManndError::OperationFailed(
                    "passwd entry exceeded buffer limit".into(),
                ));
            }
            continue;
        }
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc).into());
        }
        if result.is_null() {
            return Err(ManndError::OperationFailed(format!(
                "UID {uid} has no home directory"
            )));
        }

        // SAFETY: `result` is non-null, so `getpwuid_r` initialized `pwd` backed by `buf`.
        let pw_dir = unsafe { (*result).pw_dir };
        if pw_dir.is_null() {
            return Err(ManndError::OperationFailed(format!(
                "UID {uid} has no home directory"
            )));
        }
        let bytes = unsafe { CStr::from_ptr(pw_dir) }.to_bytes();
        return Ok(PathBuf::from(OsStr::from_bytes(bytes)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_current_uid_home() {
        let home = uid_to_home(unsafe { libc::geteuid() }).unwrap();
        assert!(home.is_absolute());
    }
}
