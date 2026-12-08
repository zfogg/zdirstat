use std::{
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

use crate::index::{NativePath, Stamp, decode_issue_kind};

pub(crate) mod path {
    use super::*;

    #[cfg(unix)]
    pub(crate) const FORMAT: &str = "unix";
    #[cfg(windows)]
    pub(crate) const FORMAT: &str = "utf16le";

    pub fn serialize<S: Serializer>(value: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!(
            "{FORMAT}:{}",
            hex::encode(NativePath::new(value).0)
        ))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        let value = String::deserialize(deserializer)?;
        let (format, encoded) = value
            .split_once(':')
            .ok_or_else(|| D::Error::custom("missing native path encoding"))?;
        if format != FORMAT {
            return Err(D::Error::custom(format!(
                "incompatible native path encoding {format:?}; expected {FORMAT}"
            )));
        }
        let bytes = hex::decode(encoded).map_err(D::Error::custom)?;
        NativePath(bytes).decode().map_err(D::Error::custom)
    }
}

pub(crate) mod time {
    use super::*;

    pub fn serialize<S: Serializer>(value: &SystemTime, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&Stamp::from(*value).0)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SystemTime, D::Error> {
        parse(&String::deserialize(deserializer)?)
    }

    pub(super) fn parse<E: serde::de::Error>(value: &str) -> Result<SystemTime, E> {
        Stamp(value.parse().map_err(E::custom)?)
            .decode()
            .map_err(E::custom)
    }
}

pub(crate) mod optional_time {
    use super::*;

    pub fn serialize<S: Serializer>(
        value: &Option<SystemTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => serializer.serialize_some(&Stamp::from(*value).0.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SystemTime>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .as_deref()
            .map(time::parse)
            .transpose()
    }
}

pub(crate) mod issue_kind {
    use super::*;

    pub fn serialize<S: Serializer>(
        kind: &io::ErrorKind,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{kind:?}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<io::ErrorKind, D::Error> {
        Ok(decode_issue_kind(&String::deserialize(deserializer)?))
    }
}

pub(crate) mod object_id {
    use super::*;

    pub fn serialize<S: Serializer>(value: &u128, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.collect_str(value)
        } else {
            // Keep the persistent index's existing bincode layout.
            serializer.serialize_u128(*value)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u128, D::Error> {
        if deserializer.is_human_readable() {
            String::deserialize(deserializer)?
                .parse()
                .map_err(D::Error::custom)
        } else {
            u128::deserialize(deserializer)
        }
    }
}
