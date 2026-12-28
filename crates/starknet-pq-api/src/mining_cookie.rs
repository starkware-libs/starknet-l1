//! The cookie file of the mining calls (design §6.8), as Bitcoin Core's `.cookie`: a
//! credential the process makes for itself at every start and writes to a file that only its
//! owner reads, for pool software on the same machine to read.
//!
//! The file is one line, `__cookie__:<password>`, without a line end: the user is always
//! [`COOKIE_USER`] and the password is 64 hex digits of 32 random bytes from the operating
//! system. It is written under a temporary name of this process's own and renamed, so a reader
//! never sees half of it, and it is removed when the [`CookieFile`] is dropped.
//!
//! Dropping removes whatever is at the path, as Bitcoin Core does. A process therefore makes
//! its cookie only once it holds what makes it the one node of its data directory and has
//! bound its listener: a second one started by mistake must not replace, and then remove, the
//! cookie of the one that runs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use starknet_pq_net::private_file::write_replacing;
use zeroize::Zeroizing;

use crate::mining_credential::UserPassword;

/// The user of a cookie credential, as in Bitcoin Core.
pub const COOKIE_USER: &str = "__cookie__";
/// The random bytes of a cookie's password.
const COOKIE_PASSWORD_BYTES: usize = 32;

/// A cookie file this process wrote. Dropping it removes the file.
pub struct CookieFile {
    path: PathBuf,
}

impl CookieFile {
    /// Makes a new cookie, writes it to `path` in place of any file there, and returns the
    /// file with the credential the cookie is. On Unix the file is readable and writable by
    /// its owner alone.
    ///
    /// # Errors
    ///
    /// The operating system gave no random bytes, or the file could not be written.
    pub fn create(path: &Path) -> io::Result<(Self, UserPassword)> {
        let mut random = Zeroizing::new([0u8; COOKIE_PASSWORD_BYTES]);
        getrandom::fill(random.as_mut_slice())?;
        Self::write(path, &random)
    }

    /// [`Self::create`] with `random` as the password's random bytes.
    fn write(
        path: &Path,
        random: &[u8; COOKIE_PASSWORD_BYTES],
    ) -> io::Result<(Self, UserPassword)> {
        let mut password = Zeroizing::new(String::with_capacity(2 * COOKIE_PASSWORD_BYTES));
        for byte in random {
            password.push(lower_hex_digit(byte >> 4));
            password.push(lower_hex_digit(byte & 0x0f));
        }
        let credential = UserPassword::new(COOKIE_USER, &password)
            .expect("the cookie's user has no colon and its password is not empty");
        let line = Zeroizing::new(format!("{COOKIE_USER}:{}", password.as_str()));

        // The process's ID is in the name, so that two processes that start on one path do
        // not write, remove or rename each other's temporary file.
        let temporary_suffix = format!(".{}.tmp", std::process::id());
        write_replacing(path, &temporary_suffix, line.as_bytes())?;
        Ok((
            Self {
                path: path.to_path_buf(),
            },
            credential,
        ))
    }

    /// Where the cookie is.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CookieFile {
    fn drop(&mut self) {
        // The process is stopping its listener: a file that is gone already is as good.
        let _ = fs::remove_file(&self.path);
    }
}

/// The lowercase hex digit of `nibble`, which is below 16. Without a branch or a table: the
/// nibble is of a password.
fn lower_hex_digit(nibble: u8) -> char {
    let past_nine = u8::from(nibble > 9);
    char::from(b'0' + nibble + past_nine * (b'a' - b'0' - 10))
}

#[cfg(test)]
#[path = "mining_cookie_test.rs"]
mod mining_cookie_test;
