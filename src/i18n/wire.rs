//! A [`Locale`] on the wire: its [`code`](Locale::code) as a JSON string.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::Locale;

impl Serialize for Locale {
    /// Writes the locale as its code, e.g. `"de"`.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.code())
    }
}

impl<'de> Deserialize<'de> for Locale {
    /// Reads a stored code back; a code no locale carries is English.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = String::deserialize(deserializer)?;
        Ok(Self::from_code_or_default(&code))
    }
}
