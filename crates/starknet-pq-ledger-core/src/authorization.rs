//! Authorization under the default account policy.
//!
//! An address is the hash of a public key with its scheme's tag,
//! addr = H(`ADDRESS_TAG`, scheme tag || pk), and the default policy accepts a transaction
//! signed by that key. The key travels with the transaction's signature and is not part of the
//! account's record, so an address is one hash whatever the size of the key.
//!
//! The signature scheme is configurable. [`SignatureScheme`] lists the schemes an account can
//! use; a public key names its scheme, and the address hashes the scheme's tag with the key, so an
//! address commits to one scheme. All four are hash-based, with 32-byte keys; the 128s sets have
//! 7,856-byte signatures and the 128f sets 17,088-byte ones. The two SLH-DSA-SHA2 sets are NIST
//! standards from a RustCrypto crate, whose own known-answer tests cover them; the two SLH-BLAKE2s
//! sets are this repository's:
//!
//! - SLH-DSA-SHA2-128s (FIPS 205, the `slh-dsa` crate): its security rests on SHA-256 alone.
//! - SLH-BLAKE2s-128s (the `slh_dsa` and `slh_blake2s` modules): the same algorithms and sizes with
//!   BLAKE2s, the ledger's hash, in place of SHA-256, so a circuit can verify it cheaply. Not a
//!   NIST parameter set: the algorithms pass the FIPS 205 vectors under SHAKE, and only the
//!   BLAKE2s instantiation is this repository's own.
//! - SLH-BLAKE2s-128f (the same modules): the 128f ("fast") parameters with BLAKE2s — 32-byte keys
//!   and 17,088-byte signatures, faster to sign than 128s. Its `H_msg` is MGF1-BLAKE2s, since the
//!   34-byte digest exceeds BLAKE2s's 32-byte output.
//! - SLH-DSA-SHA2-128f (FIPS 205, the `slh-dsa` crate): SLH-DSA-SHA2-128s's hash at the 128f
//!   parameters — 32-byte keys and 17,088-byte signatures, faster to sign.
//!
//! The circuit library supports both SLH-BLAKE2s variants and SLH-DSA-SHA2-128s.
//! The current authorization proof formats cover only SLH-BLAKE2s-128s.
//!
//! Signing is deterministic in all four, so a key signs a message the same way every time and
//! needs no randomness: SLH-DSA's deterministic variant (FIPS 205 Algorithm 22 with `opt_rand` set
//! to `PK.seed`).
//!
//! A signed message is a transaction hash, under its own ledger-hash tag, and the context string
//! of every scheme names the role ([`TX_AUTHORIZATION_CONTEXT`]), so a signature made for another
//! purpose never verifies as a transaction's.

use core::fmt;

use slh_dsa::{ParameterSet, Sha2_128f, Sha2_128s};
#[cfg(feature = "serde")]
use starknet_pq_primitives::lower_hex::serialize_prefixed_hex;

use crate::Address;
use crate::domain_tags::ADDRESS_TAG;
use crate::encoding::{Decode, DecodeError, Encode, Reader};
use crate::hash::hash_encoded;
use crate::slh_blake2s::Blake2sSlh;
use crate::slh_dsa as slh;
use crate::transaction::{KeyHash, TxHash};

/// Context string of a transaction authorization, whose message is the transaction hash.
pub const TX_AUTHORIZATION_CONTEXT: &[u8] = b"SNPQ/TX-AUTHORIZATION/v0";

/// A signature scheme the default policy verifies. Encoded as a one-byte tag: 1 for
/// SLH-DSA-SHA2-128s, 2 for SLH-BLAKE2s-128s, 3 for SLH-BLAKE2s-128f, 4 for SLH-DSA-SHA2-128f.
/// Tag 0 was a scheme since removed, and is not given to another: an encoding that carries it
/// does not decode.
///
/// As JSON, its name in snake case: `"slh_dsa_sha2_128s"`, `"slh_blake2s_128s"`,
/// `"slh_blake2s_128f"` or `"slh_dsa_sha2_128f"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum SignatureScheme {
    /// SLH-DSA-SHA2-128s (FIPS 205): the SHA-256 instantiation at NIST category 1, with small
    /// signatures and slow signing.
    SlhDsaSha2_128s,
    /// SLH-BLAKE2s-128s: SLH-DSA's algorithms at the 128s parameters with BLAKE2s (see the
    /// `slh_blake2s` module).
    #[cfg_attr(feature = "serde", serde(rename = "slh_blake2s_128s"))]
    SlhBlake2s128s,
    /// SLH-BLAKE2s-128f: SLH-DSA's algorithms at the 128f parameters with BLAKE2s (see the
    /// `slh_blake2s` module). Larger signatures (17,088 bytes) and faster signing than 128s; its
    /// `H_msg` is MGF1-BLAKE2s.
    #[cfg_attr(feature = "serde", serde(rename = "slh_blake2s_128f"))]
    SlhBlake2s128f,
    /// SLH-DSA-SHA2-128f (FIPS 205): the SHA-256 instantiation at the 128f parameters, NIST
    /// category 1, with larger signatures (17,088 bytes) and faster signing than 128s.
    SlhDsaSha2_128f,
}

impl SignatureScheme {
    /// Every scheme, in tag order.
    pub const ALL: [Self; 4] = [
        Self::SlhDsaSha2_128s,
        Self::SlhBlake2s128s,
        Self::SlhBlake2s128f,
        Self::SlhDsaSha2_128f,
    ];

    const SLH_DSA_SHA2_128S_TAG: u8 = 1;
    const SLH_BLAKE2S_128S_TAG: u8 = 2;
    const SLH_BLAKE2S_128F_TAG: u8 = 3;
    const SLH_DSA_SHA2_128F_TAG: u8 = 4;

    /// Bytes of an encoded public key: SLH-DSA's `PK.seed || PK.root` (FIPS 205 Section 9.1).
    pub const fn public_key_bytes(self) -> usize {
        match self {
            Self::SlhDsaSha2_128s
            | Self::SlhBlake2s128s
            | Self::SlhBlake2s128f
            | Self::SlhDsaSha2_128f => 32,
        }
    }

    /// Bytes of an encoded signature: SLH-DSA's `R || SIG_FORS || SIG_HT` (FIPS 205 Section 9.2).
    pub const fn signature_bytes(self) -> usize {
        match self {
            Self::SlhDsaSha2_128s | Self::SlhBlake2s128s => 7_856,
            Self::SlhBlake2s128f | Self::SlhDsaSha2_128f => 17_088,
        }
    }

    /// Bytes of a signing-key seed: SLH-DSA's `SK.seed || SK.prf || PK.seed` (FIPS 205
    /// Algorithm 18).
    pub const fn seed_bytes(self) -> usize {
        match self {
            Self::SlhDsaSha2_128s
            | Self::SlhBlake2s128s
            | Self::SlhBlake2s128f
            | Self::SlhDsaSha2_128f => 48,
        }
    }

    /// The scheme's name as its standard writes it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::SlhDsaSha2_128s => "SLH-DSA-SHA2-128s",
            Self::SlhBlake2s128s => "SLH-BLAKE2s-128s",
            Self::SlhBlake2s128f => "SLH-BLAKE2s-128f",
            Self::SlhDsaSha2_128f => "SLH-DSA-SHA2-128f",
        }
    }

    /// The scheme whose [`Self::name`] is `name`, whatever the case of its letters, as a command
    /// line names one; `None` if no scheme has that name.
    pub fn from_name_ignoring_case(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|scheme| scheme.name().eq_ignore_ascii_case(name))
    }

    /// The one-byte wire ID used by public keys, signatures and network discovery.
    pub const fn tag(self) -> u8 {
        match self {
            Self::SlhDsaSha2_128s => Self::SLH_DSA_SHA2_128S_TAG,
            Self::SlhBlake2s128s => Self::SLH_BLAKE2S_128S_TAG,
            Self::SlhBlake2s128f => Self::SLH_BLAKE2S_128F_TAG,
            Self::SlhDsaSha2_128f => Self::SLH_DSA_SHA2_128F_TAG,
        }
    }

    const fn authorization_bytes(self) -> usize {
        1 + self.public_key_bytes() + self.signature_bytes()
    }
}

/// The scheme's name, as [`SignatureScheme::name`].
impl fmt::Display for SignatureScheme {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

impl Encode for SignatureScheme {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.push(self.tag());
    }
}

impl Decode for SignatureScheme {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.read_u8()? {
            Self::SLH_DSA_SHA2_128S_TAG => Ok(Self::SlhDsaSha2_128s),
            Self::SLH_BLAKE2S_128S_TAG => Ok(Self::SlhBlake2s128s),
            Self::SLH_BLAKE2S_128F_TAG => Ok(Self::SlhBlake2s128f),
            Self::SLH_DSA_SHA2_128F_TAG => Ok(Self::SlhDsaSha2_128f),
            tag => Err(DecodeError::UnknownTag {
                type_name: "SignatureScheme",
                tag,
            }),
        }
    }
}

/// Longest encoded [`Authorization`], in bytes: the longest of any scheme's whole authorization,
/// its tag, key and signature together.
pub const MAX_AUTHORIZATION_BYTES: usize = {
    let mut longest = 0;
    let mut index = 0;
    while index < SignatureScheme::ALL.len() {
        let len = SignatureScheme::ALL[index].authorization_bytes();
        if len > longest {
            longest = len;
        }
        index += 1;
    }
    longest
};

/// Bytes of the wrong length for a key, signature or seed of `scheme`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchemeLengthError {
    pub scheme: SignatureScheme,
    /// The length `scheme` needs.
    pub expected: usize,
    /// The length given.
    pub len: usize,
}

impl fmt::Display for SchemeLengthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} needs {} bytes, got {}",
            self.scheme, self.expected, self.len
        )
    }
}

impl std::error::Error for SchemeLengthError {}

/// A public key of one of the schemes, as that scheme encodes it. Every byte string of the
/// scheme's length is a key, so every value is well-formed.
///
/// Encoded as the scheme's tag, then the key's bytes.
/// Ordering follows the wire order of the scheme tag, then the public key bytes.
///
/// As JSON, `scheme`, and `public_key`: the key's bytes without the scheme's tag, as `0x` and
/// lowercase hex.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct PublicKey {
    scheme: SignatureScheme,
    #[cfg_attr(
        feature = "serde",
        serde(rename = "public_key", serialize_with = "serialize_prefixed_hex")
    )]
    bytes: Box<[u8]>,
}

impl PublicKey {
    /// A `scheme` key from its encoding, which must be `scheme.public_key_bytes()` long.
    pub fn new(scheme: SignatureScheme, bytes: &[u8]) -> Result<Self, SchemeLengthError> {
        Ok(Self {
            scheme,
            bytes: boxed_bytes(scheme, scheme.public_key_bytes(), bytes)?,
        })
    }

    /// The key's scheme.
    pub fn scheme(&self) -> SignatureScheme {
        self.scheme
    }

    /// The encoded key, without the scheme's tag.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The key's hash: H(`ADDRESS_TAG`, scheme tag || the encoded key).
    pub fn key_hash(&self) -> KeyHash {
        KeyHash(hash_encoded(ADDRESS_TAG, self))
    }

    /// The address of the account this key controls under the default policy: the key's
    /// hash ([`Self::key_hash`]).
    pub fn address(&self) -> Address {
        Address(self.key_hash().0)
    }
}

/// `PublicKey(<scheme>, address=<hex>)`: a key can be long, and its address identifies it.
impl fmt::Debug for PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "PublicKey({}, address={})",
            self.scheme,
            self.address()
        )
    }
}

impl Encode for PublicKey {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.scheme.encode_to(out);
        out.extend_from_slice(&self.bytes);
    }
}

impl Decode for PublicKey {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let scheme = SignatureScheme::decode_from(reader)?;
        Ok(Self {
            scheme,
            bytes: reader.take(scheme.public_key_bytes())?.into(),
        })
    }
}

impl AsRef<PublicKey> for PublicKey {
    fn as_ref(&self) -> &PublicKey {
        self
    }
}

/// A signature of one of the schemes, as that scheme encodes it. Every byte string of the
/// scheme's length is a signature encoding, of some message or of none.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Signature {
    scheme: SignatureScheme,
    bytes: Box<[u8]>,
}

impl Signature {
    /// A `scheme` signature from its encoding, which must be `scheme.signature_bytes()` long.
    pub fn new(scheme: SignatureScheme, bytes: &[u8]) -> Result<Self, SchemeLengthError> {
        Ok(Self {
            scheme,
            bytes: boxed_bytes(scheme, scheme.signature_bytes(), bytes)?,
        })
    }

    /// The signature's scheme.
    pub fn scheme(&self) -> SignatureScheme {
        self.scheme
    }

    /// The encoded signature.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// `Signature(<scheme>, <first 8 bytes in hex>…)`.
impl fmt::Debug for Signature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Signature({}, ", self.scheme)?;
        for byte in &self.bytes[..8] {
            write!(formatter, "{byte:02x}")?;
        }
        write!(formatter, "…)")
    }
}

/// Checks that `bytes` is `expected` long for `scheme`, and boxes it.
fn boxed_bytes(
    scheme: SignatureScheme,
    expected: usize,
    bytes: &[u8],
) -> Result<Box<[u8]>, SchemeLengthError> {
    if bytes.len() != expected {
        return Err(SchemeLengthError {
            scheme,
            expected,
            len: bytes.len(),
        });
    }
    Ok(bytes.into())
}

/// What the default policy requires to accept a transaction: the account's public
/// key, whose address is H(`ADDRESS_TAG`, scheme tag || key), and a signature by it under the
/// key's scheme. It never reaches the chain.
///
/// Encoded as the public key (the scheme's tag, then the key) and then the signature, whose length
/// the tag fixes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Authorization {
    public_key: PublicKey,
    signature: Signature,
}

impl Authorization {
    /// An authorization of `public_key` and `signature`, which must be of the same scheme.
    pub fn new(public_key: PublicKey, signature: Signature) -> Result<Self, SchemeMismatch> {
        if public_key.scheme != signature.scheme {
            return Err(SchemeMismatch {
                key: public_key.scheme,
                signature: signature.scheme,
            });
        }
        Ok(Self {
            public_key,
            signature,
        })
    }

    /// The scheme of the key and the signature.
    pub fn scheme(&self) -> SignatureScheme {
        self.public_key.scheme
    }

    /// The public key.
    pub fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    /// The signature.
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    /// The length of the encoding, in bytes, computed without encoding it: the scheme's tag,
    /// key and signature, whose lengths the scheme fixes. At most [`MAX_AUTHORIZATION_BYTES`].
    pub const fn encoded_len(&self) -> usize {
        self.public_key.scheme.authorization_bytes()
    }

    /// True when the signature verifies on `tx_hash` under [`TX_AUTHORIZATION_CONTEXT`] for the
    /// authorization's own key. It says nothing about whose key that is: the caller checks the
    /// key against the account's policy ([`Self::public_key`]).
    #[must_use]
    pub fn is_valid_signature(&self, tx_hash: &TxHash) -> bool {
        self.is_valid_signature_on(tx_hash.as_bytes(), TX_AUTHORIZATION_CONTEXT)
    }

    fn is_valid_signature_on(&self, message: &[u8], context: &[u8]) -> bool {
        let key_bytes = self.public_key.as_bytes();
        let signature_bytes = self.signature.as_bytes();
        match self.scheme() {
            SignatureScheme::SlhDsaSha2_128s => is_valid_slh_dsa_signature::<Sha2_128s>(
                key_bytes,
                signature_bytes,
                message,
                context,
            ),
            SignatureScheme::SlhDsaSha2_128f => is_valid_slh_dsa_signature::<Sha2_128f>(
                key_bytes,
                signature_bytes,
                message,
                context,
            ),
            scheme @ (SignatureScheme::SlhBlake2s128s | SignatureScheme::SlhBlake2s128f) => {
                let params = slh_blake2s_params(scheme);
                let (pk_seed, pk_root) = key_bytes.split_at(slh::N);
                let message =
                    slh::pure_message(context, message).expect("both contexts are under 256 bytes");
                slh::verify_internal::<Blake2sSlh>(
                    params,
                    &message,
                    signature_bytes,
                    pk_seed.try_into().expect("half of a 32-byte key"),
                    pk_root.try_into().expect("half of a 32-byte key"),
                )
            }
        }
    }
}

impl Encode for Authorization {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.public_key.encode_to(out);
        out.extend_from_slice(&self.signature.bytes);
    }
}

impl Decode for Authorization {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let public_key = PublicKey::decode_from(reader)?;
        let scheme = public_key.scheme;
        let signature = Signature {
            scheme,
            bytes: reader.take(scheme.signature_bytes())?.into(),
        };
        Ok(Self {
            public_key,
            signature,
        })
    }
}

impl AsRef<PublicKey> for Authorization {
    fn as_ref(&self) -> &PublicKey {
        self.public_key()
    }
}

/// A key and a signature of different schemes cannot make an authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchemeMismatch {
    pub key: SignatureScheme,
    pub signature: SignatureScheme,
}

impl fmt::Display for SchemeMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a {} key with a {} signature",
            self.key, self.signature
        )
    }
}

impl std::error::Error for SchemeMismatch {}

/// Signing failed. The `slh-dsa` crate refuses a context string over 255 bytes; the contexts
/// signed here are constants under that, so no key of any scheme reports it today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SigningError;

impl fmt::Display for SigningError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "signing found no signature")
    }
}

impl std::error::Error for SigningError {}

/// The secret key of one scheme.
enum SchemeSigningKey {
    SlhDsaSha2_128s(slh_dsa::SigningKey<Sha2_128s>),
    SlhDsaSha2_128f(slh_dsa::SigningKey<Sha2_128f>),
    /// The ledger's BLAKE2s SLH-DSA at either parameter set: the four n-byte parts, its seeds
    /// zeroized on drop. Which set is the key's scheme, held by its [`PublicKey`].
    SlhBlake2s(slh::SecretKey),
}

/// A signing key of one of the schemes. Secret: it implements neither `Clone` nor `Display`, its
/// `Debug` shows only its scheme and address, and the scheme's crate zeroizes it on drop.
pub struct SigningKey {
    secret_key: SchemeSigningKey,
    public_key: PublicKey,
}

impl SigningKey {
    /// The `scheme` key derived from `seed`, which must be `scheme.seed_bytes()` long: see
    /// [`Self::slh_dsa_sha2_128s`] and [`Self::slh_blake2s_128s`].
    pub fn from_seed(scheme: SignatureScheme, seed: &[u8]) -> Result<Self, SchemeLengthError> {
        let seed = seed.try_into().map_err(|_| SchemeLengthError {
            scheme,
            expected: scheme.seed_bytes(),
            len: seed.len(),
        })?;
        Ok(match scheme {
            SignatureScheme::SlhDsaSha2_128s => Self::slh_dsa_sha2_128s(seed),
            SignatureScheme::SlhBlake2s128s => Self::slh_blake2s_128s(seed),
            SignatureScheme::SlhBlake2s128f => Self::slh_blake2s_128f(seed),
            SignatureScheme::SlhDsaSha2_128f => Self::slh_dsa_sha2_128f(seed),
        })
    }

    /// The SLH-DSA-SHA2-128s key derived from `seed`, which is `SK.seed || SK.prf || PK.seed`,
    /// 16 bytes each (FIPS 205 Algorithm 18, slh_keygen_internal). The seed is the whole secret:
    /// it must come from a cryptographic RNG and stay secret; the caller zeroizes it.
    pub fn slh_dsa_sha2_128s(seed: &[u8; 48]) -> Self {
        Self::slh_dsa(
            SignatureScheme::SlhDsaSha2_128s,
            SchemeSigningKey::SlhDsaSha2_128s,
            seed,
        )
    }

    /// The SLH-DSA-SHA2-128f key derived from `seed`, as [`Self::slh_dsa_sha2_128s`] at the 128f
    /// parameters.
    pub fn slh_dsa_sha2_128f(seed: &[u8; 48]) -> Self {
        Self::slh_dsa(
            SignatureScheme::SlhDsaSha2_128f,
            SchemeSigningKey::SlhDsaSha2_128f,
            seed,
        )
    }

    /// The `slh-dsa` crate's key of `scheme`, whose parameter set is `P`, from its 48-byte seed.
    /// `wrap` is `scheme`'s variant of [`SchemeSigningKey`].
    fn slh_dsa<P: ParameterSet>(
        scheme: SignatureScheme,
        wrap: fn(slh_dsa::SigningKey<P>) -> SchemeSigningKey,
        seed: &[u8; 48],
    ) -> Self {
        let (sk_seed, rest) = seed.split_at(16);
        let (sk_prf, pk_seed) = rest.split_at(16);
        let secret_key = slh_dsa::SigningKey::<P>::slh_keygen_internal(sk_seed, sk_prf, pk_seed);
        let verifying_key: &slh_dsa::VerifyingKey<P> = secret_key.as_ref();
        let public_key = PublicKey::new(scheme, verifying_key.to_bytes().as_slice())
            .expect("SLH-DSA encodes keys at its key size");
        Self {
            secret_key: wrap(secret_key),
            public_key,
        }
    }

    /// The SLH-BLAKE2s-128s key derived from `seed`, which is `SK.seed || SK.prf || PK.seed`, 16
    /// bytes each, as for SLH-DSA (FIPS 205 Algorithm 18, slh_keygen_internal, over BLAKE2s). The
    /// seed is the whole secret: it must come from a cryptographic RNG and stay secret; the caller
    /// zeroizes it.
    pub fn slh_blake2s_128s(seed: &[u8; 48]) -> Self {
        Self::slh_blake2s(SignatureScheme::SlhBlake2s128s, seed)
    }

    /// The SLH-BLAKE2s-128f key derived from `seed`, as [`Self::slh_blake2s_128s`] at the 128f
    /// parameters.
    pub fn slh_blake2s_128f(seed: &[u8; 48]) -> Self {
        Self::slh_blake2s(SignatureScheme::SlhBlake2s128f, seed)
    }

    /// The SLH-BLAKE2s key of `scheme` (128s or 128f) from its 48-byte seed.
    fn slh_blake2s(scheme: SignatureScheme, seed: &[u8; 48]) -> Self {
        // Copied from the borrowed seed straight into the key, which zeroizes them on drop.
        let mut secret_key = slh::SecretKey {
            sk_seed: [0; slh::N],
            sk_prf: [0; slh::N],
            pk_seed: [0; slh::N],
            pk_root: [0; slh::N],
        };
        secret_key.sk_seed.copy_from_slice(&seed[..slh::N]);
        secret_key.sk_prf.copy_from_slice(&seed[slh::N..2 * slh::N]);
        secret_key.pk_seed.copy_from_slice(&seed[2 * slh::N..]);
        secret_key.pk_root = slh::keygen_internal::<Blake2sSlh>(
            slh_blake2s_params(scheme),
            &secret_key.sk_seed,
            &secret_key.pk_seed,
        );
        let public_key = PublicKey::new(scheme, &[secret_key.pk_seed, secret_key.pk_root].concat())
            .expect("PK.seed || PK.root is 32 bytes");
        Self {
            secret_key: SchemeSigningKey::SlhBlake2s(secret_key),
            public_key,
        }
    }

    /// The key's scheme.
    pub fn scheme(&self) -> SignatureScheme {
        self.public_key.scheme
    }

    /// The public key.
    pub fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    /// The address of the account this key controls under the default policy.
    pub fn address(&self) -> Address {
        self.public_key.address()
    }

    /// An authorization of the transaction with hash `tx_hash`: a signature on it under
    /// [`TX_AUTHORIZATION_CONTEXT`].
    pub fn authorize_tx(&self, tx_hash: &TxHash) -> Result<Authorization, SigningError> {
        self.authorize(tx_hash.as_bytes(), TX_AUTHORIZATION_CONTEXT)
    }

    fn authorize(&self, message: &[u8], context: &[u8]) -> Result<Authorization, SigningError> {
        let signature_bytes = match &self.secret_key {
            SchemeSigningKey::SlhDsaSha2_128s(secret_key) => {
                sign_slh_dsa(secret_key, message, context)?
            }
            SchemeSigningKey::SlhDsaSha2_128f(secret_key) => {
                sign_slh_dsa(secret_key, message, context)?
            }
            // Deterministic: opt_rand is PK.seed (FIPS 205 Algorithm 22).
            SchemeSigningKey::SlhBlake2s(secret_key) => slh::sign_internal::<Blake2sSlh>(
                slh_blake2s_params(self.scheme()),
                &slh::pure_message(context, message).expect("both contexts are under 256 bytes"),
                secret_key,
                &secret_key.pk_seed,
            ),
        };
        let signature = Signature::new(self.scheme(), &signature_bytes)
            .expect("each scheme encodes signatures at its signature size");
        Ok(Authorization::new(self.public_key.clone(), signature)
            .expect("the key and the signature are of this key's scheme"))
    }
}

/// `SigningKey(<scheme>, address=<hex>)`: never key material.
impl fmt::Debug for SigningKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "SigningKey({}, address={})",
            self.scheme(),
            self.address()
        )
    }
}

/// The `slh_dsa` parameter set of an SLH-BLAKE2s scheme.
const fn slh_blake2s_params(scheme: SignatureScheme) -> &'static slh::Params {
    match scheme {
        SignatureScheme::SlhBlake2s128s => &slh::SMALL_128,
        SignatureScheme::SlhBlake2s128f => &slh::FAST_128,
        SignatureScheme::SlhDsaSha2_128s | SignatureScheme::SlhDsaSha2_128f => {
            panic!("called for the SLH-BLAKE2s schemes only")
        }
    }
}

/// Whether an `slh-dsa` signature of parameter set `P` verifies on `message` under `context`.
/// Both lengths are already the scheme's: the constructors and the decoders check them.
fn is_valid_slh_dsa_signature<P: ParameterSet>(
    key_bytes: &[u8],
    signature_bytes: &[u8],
    message: &[u8],
    context: &[u8],
) -> bool {
    let verifying_key = slh_dsa::VerifyingKey::<P>::try_from(key_bytes)
        .expect("a PublicKey has its scheme's key size");
    // The crate's decoder refuses only another length, which `Signature` rules out.
    slh_dsa::Signature::<P>::try_from(signature_bytes).is_ok_and(|signature| {
        verifying_key
            .try_verify_with_context(message, context, &signature)
            .is_ok()
    })
}

/// Signs `message` under `context` with an `slh-dsa` key, deterministically: no `opt_rand`, so
/// the crate uses `PK.seed` (FIPS 205 Algorithm 22).
fn sign_slh_dsa<P: ParameterSet>(
    secret_key: &slh_dsa::SigningKey<P>,
    message: &[u8],
    context: &[u8],
) -> Result<Vec<u8>, SigningError> {
    Ok(secret_key
        .try_sign_with_context(message, context, None)
        .map_err(|_| SigningError)?
        .to_bytes()
        .to_vec())
}

#[cfg(test)]
#[path = "authorization_test.rs"]
mod authorization_test;
