//! The signature schemes a network accepts (`docs/agents/WORKING_DESIGN.md`, "The signature
//! scheme"): a transaction signed under a scheme of the set can be included.

use core::fmt;

use crate::SignatureScheme;

// One bit per scheme of `SignatureScheme::ALL`.
const _: () = assert!(SignatureScheme::ALL.len() <= u16::BITS as usize);

/// A set of signature schemes with at least one member. Its members are listed, and so shown,
/// in tag order ([`SignatureScheme::ALL`]), whatever the order they were given in, so that one
/// set has one form.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SchemeSet {
    /// Bit `i` is set when `SignatureScheme::ALL[i]` is a member; never zero.
    members: u16,
}

impl SchemeSet {
    /// The set of `schemes`, in any order.
    ///
    /// # Errors
    ///
    /// [`SchemeSetError::Empty`] if `schemes` is empty, and [`SchemeSetError::Repeated`] for the
    /// first scheme it names twice.
    pub const fn new(schemes: &[SignatureScheme]) -> Result<Self, SchemeSetError> {
        let mut members = 0;
        let mut position = 0;
        while position < schemes.len() {
            let scheme = schemes[position];
            let bit = bit_of(scheme);
            if members & bit != 0 {
                return Err(SchemeSetError::Repeated(scheme));
            }
            members |= bit;
            position += 1;
        }
        if members == 0 {
            return Err(SchemeSetError::Empty);
        }
        Ok(Self { members })
    }

    /// The set of `scheme` alone.
    pub const fn single(scheme: SignatureScheme) -> Self {
        Self {
            members: bit_of(scheme),
        }
    }

    /// The set of every scheme the code supports ([`SignatureScheme::ALL`]).
    pub const fn all() -> Self {
        match Self::new(&SignatureScheme::ALL) {
            Ok(schemes) => schemes,
            Err(_) => panic!("ALL names every scheme once"),
        }
    }

    /// Whether `scheme` is a member.
    pub const fn contains(self, scheme: SignatureScheme) -> bool {
        self.members & bit_of(scheme) != 0
    }

    /// The number of members, at least 1.
    pub const fn num_schemes(self) -> usize {
        self.members.count_ones() as usize
    }

    /// The members, in tag order.
    pub fn iter(self) -> impl Iterator<Item = SignatureScheme> {
        SignatureScheme::ALL
            .into_iter()
            .filter(move |&scheme| self.contains(scheme))
    }

    /// The member with the lowest tag.
    pub fn first(self) -> SignatureScheme {
        self.iter()
            .next()
            .expect("a scheme set has at least one member by construction")
    }
}

/// The members' names in tag order, joined by commas: `SLH-DSA-SHA2-128s,SLH-BLAKE2s-128s`. One
/// shows as its name alone.
impl fmt::Display for SchemeSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, scheme) in self.iter().enumerate() {
            if position > 0 {
                formatter.write_str(",")?;
            }
            formatter.write_str(scheme.name())?;
        }
        Ok(())
    }
}

/// `SchemeSet[SLH-DSA-SHA2-128s,SLH-BLAKE2s-128s]`.
impl fmt::Debug for SchemeSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "SchemeSet[{self}]")
    }
}

/// Why a list of schemes is not a [`SchemeSet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemeSetError {
    /// The list names no scheme.
    Empty,
    /// The list names this scheme more than once.
    Repeated(SignatureScheme),
}

impl fmt::Display for SchemeSetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(formatter, "no signature scheme"),
            Self::Repeated(scheme) => {
                write!(formatter, "signature scheme {scheme} named more than once")
            }
        }
    }
}

impl std::error::Error for SchemeSetError {}

/// The bit of `scheme` in [`SchemeSet::members`]: its position in [`SignatureScheme::ALL`].
const fn bit_of(scheme: SignatureScheme) -> u16 {
    let mut position = 0;
    while position < SignatureScheme::ALL.len() {
        if SignatureScheme::ALL[position].tag() == scheme.tag() {
            return 1 << position;
        }
        position += 1;
    }
    panic!("every scheme is in SignatureScheme::ALL");
}

#[cfg(test)]
#[path = "scheme_set_test.rs"]
mod scheme_set_test;
