//! The kernel hostname used to match config keys and identify runs.

use std::ffi::CStr;
use std::io;
use std::mem::MaybeUninit;
use std::sync::OnceLock;

use crate::error::DevError;

/// Use one observation, including failure, for a CLI invocation. The kernel
/// name must be UTF-8 to match TOML keys without a lossy conversion.
pub(crate) fn hostname() -> Result<String, DevError> {
    static CACHED: OnceLock<Result<String, String>> = OnceLock::new();
    CACHED
        .get_or_init(observe)
        .clone()
        .map_err(DevError::Config)
}

fn observe() -> Result<String, String> {
    // Use the native UTS structure so the kernel's nodename field supplies
    // the bound and a failed read leaves the system error available.
    let mut uts = MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname writes to a valid, aligned utsname out-parameter.
    if unsafe { libc::uname(uts.as_mut_ptr()) } != 0 {
        return Err(format!(
            "reading the kernel hostname: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: a successful uname call initialized the structure.
    let uts = unsafe { uts.assume_init() };
    let bytes = uts.nodename.map(|byte| byte.to_ne_bytes()[0]);
    let name = CStr::from_bytes_until_nul(&bytes)
        .map_err(|_| "hostname not null-terminated".to_owned())?;
    name.to_str()
        .map(str::to_owned)
        .map_err(|e| format!("hostname is not utf-8: {e}"))
}
