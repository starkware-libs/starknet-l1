//! The JSON form of the ledger's integers wider than 32 bits.

/// Gives each named type, a wrapper around one integer, its JSON form under the `serde`
/// feature: the number as a decimal string, with no sign and no leading zero. A JSON number
/// is exact only up to 2^53 in most clients, so the node writes no integer wider than 32 bits
/// as one.
#[macro_export]
macro_rules! decimal_string_json {
    ($($name:ident),+ $(,)?) => {$(
        #[cfg(feature = "serde")]
        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(&self.0)
            }
        }
    )+};
}
