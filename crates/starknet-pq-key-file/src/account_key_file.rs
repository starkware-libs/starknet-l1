use core::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use starknet_pq_ledger_core::{SchemeLengthError, SignatureScheme, SigningKey};
use zeroize::Zeroizing;

/// The most bytes of a key file that are read. A key line is shorter than this.
const MAX_KEY_FILE_BYTES: usize = 1024;

/// An account's private key: the scheme and the seed its signing key is derived from. Its text is
/// one line: the scheme's name, a space, the seed in lowercase hex.
///
/// Secret: it implements neither `Debug` nor `Clone`, and the seed is zeroized on drop.
pub struct AccountKeyFile {
    scheme: SignatureScheme,
    /// Of `scheme.seed_bytes()` bytes.
    seed: Zeroizing<Vec<u8>>,
}

impl AccountKeyFile {
    /// A new `scheme` key, its seed from the operating system's random number generator.
    pub fn random(scheme: SignatureScheme) -> Result<Self, getrandom::Error> {
        let mut seed = Zeroizing::new(vec![0; scheme.seed_bytes()]);
        getrandom::fill(&mut seed)?;
        Ok(Self { scheme, seed })
    }

    /// The `scheme` key of `seed`, which must be `scheme.seed_bytes()` long.
    pub fn from_seed(scheme: SignatureScheme, seed: &[u8]) -> Result<Self, KeyFileError> {
        check_seed_length(scheme, seed.len())?;
        Ok(Self {
            scheme,
            seed: Zeroizing::new(seed.to_vec()),
        })
    }

    /// The key in the file at `path`, of at most 1 KiB.
    pub fn read(path: &Path) -> Result<Self, KeyFileError> {
        Self::read_from(File::open(path).map_err(KeyFileError::Io)?)
    }

    /// The key `text` holds: one line, with or without its `"\n"`.
    pub fn parse(text: &str) -> Result<Self, KeyFileError> {
        Self::parse_bytes(text.as_bytes())
    }

    /// The key `source` holds, of at most 1 KiB, read to its end.
    pub(crate) fn read_from(mut source: impl Read) -> Result<Self, KeyFileError> {
        // One byte past the cap tells a longer source from one at the cap. A buffer that never
        // grows leaves no copy of the key behind.
        let mut buffer = Zeroizing::new([0; MAX_KEY_FILE_BYTES + 1]);
        let mut num_bytes = 0;
        while num_bytes < buffer.len() {
            match source.read(&mut buffer[num_bytes..]) {
                Ok(0) => break,
                Ok(num_read_bytes) => num_bytes += num_read_bytes,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(KeyFileError::Io(error)),
            }
        }
        if num_bytes > MAX_KEY_FILE_BYTES {
            return Err(KeyFileError::TooLong);
        }
        Self::parse_bytes(&buffer[..num_bytes])
    }

    /// As [`Self::parse`]. A byte that is not ASCII is refused as part of the name or of the seed
    /// it is in.
    fn parse_bytes(text: &[u8]) -> Result<Self, KeyFileError> {
        let line = text.strip_suffix(b"\n").unwrap_or(text);
        if line.contains(&b'\n') {
            return Err(KeyFileError::NotOneLine);
        }
        // The name ends at the first space. A line without one is all name and no seed.
        let mut parts = line.splitn(2, |&byte| byte == b' ');
        let scheme = parts
            .next()
            .and_then(|name| {
                SignatureScheme::ALL
                    .into_iter()
                    .find(|scheme| scheme.name().as_bytes() == name)
            })
            .ok_or(KeyFileError::UnknownScheme)?;
        let seed_hex = parts.next().unwrap_or_default();
        if !seed_hex.len().is_multiple_of(2) {
            return Err(KeyFileError::NotHex);
        }
        check_seed_length(scheme, seed_hex.len() / 2)?;
        let mut seed = Zeroizing::new(vec![0; scheme.seed_bytes()]);
        // Constant-time in the digits: no branch or table on them, and one check after the last.
        base16ct::lower::decode(seed_hex, &mut seed).map_err(|_| KeyFileError::NotHex)?;
        Ok(Self { scheme, seed })
    }

    /// The key as its file holds it, ending in `"\n"`.
    pub fn to_line(&self) -> Zeroizing<String> {
        let mut seed_hex = Zeroizing::new(vec![0; 2 * self.seed.len()]);
        let seed_hex = base16ct::lower::encode_str(&self.seed, &mut seed_hex)
            .expect("the buffer holds two digits a byte of the seed");
        let name = self.scheme.name();
        // Sized at once, so no copy of the key is left behind by a reallocation.
        let mut line = Zeroizing::new(String::with_capacity(name.len() + seed_hex.len() + 2));
        line.push_str(name);
        line.push(' ');
        line.push_str(seed_hex);
        line.push('\n');
        line
    }

    /// The signing key of the seed.
    pub fn signing_key(&self) -> SigningKey {
        SigningKey::from_seed(self.scheme, &self.seed)
            .expect("every constructor gives a seed of the scheme's length")
    }

    /// The seed, the whole secret.
    pub fn seed(&self) -> &[u8] {
        &self.seed
    }
}

/// Why a key file was refused. No message of it shows any of the file's text.
#[derive(Debug)]
pub enum KeyFileError {
    /// The file could not be opened or read.
    Io(io::Error),
    /// The file is longer than 1 KiB.
    TooLong,
    /// The file holds more than one line.
    NotOneLine,
    /// The line does not start with the name of a signature scheme.
    UnknownScheme,
    /// The seed is not lowercase hex, two digits a byte.
    NotHex,
    /// The seed is not of its scheme's length.
    WrongLength(SchemeLengthError),
}

impl fmt::Display for KeyFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "cannot read the key file: {error}"),
            Self::TooLong => write!(
                formatter,
                "the key file is longer than {MAX_KEY_FILE_BYTES} bytes"
            ),
            Self::NotOneLine => formatter.write_str("the key file holds more than one line"),
            Self::UnknownScheme => {
                formatter.write_str("the key file does not start with a signature scheme's name")
            }
            Self::NotHex => formatter.write_str("the seed is not lowercase hex, two digits a byte"),
            Self::WrongLength(error) => write!(formatter, "the seed's length is wrong: {error}"),
        }
    }
}

impl std::error::Error for KeyFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::WrongLength(error) => Some(error),
            Self::TooLong | Self::NotOneLine | Self::UnknownScheme | Self::NotHex => None,
        }
    }
}

fn check_seed_length(scheme: SignatureScheme, num_bytes: usize) -> Result<(), KeyFileError> {
    if num_bytes == scheme.seed_bytes() {
        Ok(())
    } else {
        Err(KeyFileError::WrongLength(SchemeLengthError {
            scheme,
            expected: scheme.seed_bytes(),
            len: num_bytes,
        }))
    }
}

#[cfg(test)]
#[path = "account_key_file_test.rs"]
mod account_key_file_test;
