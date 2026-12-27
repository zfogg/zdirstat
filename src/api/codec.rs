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
        serializer.collect_str(&EncodedPath(value))
    }

    struct EncodedPath<'a>(&'a Path);

    impl std::fmt::Display for EncodedPath<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(FORMAT)?;
            f.write_str(":")?;
            #[cfg(unix)]
            let bytes = {
                use std::os::unix::ffi::OsStrExt;
                self.0.as_os_str().as_bytes().iter().copied()
            };
            #[cfg(windows)]
            let bytes = {
                use std::os::windows::ffi::OsStrExt;
                self.0.as_os_str().encode_wide().flat_map(u16::to_le_bytes)
            };
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut chunk = [0_u8; 512];
            let mut used = 0;
            for byte in bytes {
                chunk[used] = HEX[usize::from(byte >> 4)];
                chunk[used + 1] = HEX[usize::from(byte & 15)];
                used += 2;
                if used == chunk.len() {
                    f.write_str(std::str::from_utf8(&chunk).map_err(|_| std::fmt::Error)?)?;
                    used = 0;
                }
            }
            f.write_str(std::str::from_utf8(&chunk[..used]).map_err(|_| std::fmt::Error)?)
        }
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

pub(crate) mod optional_path {
    use serde::{Serialize, Serializer};

    use super::*;

    #[derive(Deserialize)]
    struct Native(#[serde(with = "super::path")] PathBuf);
    #[derive(Serialize)]
    struct NativeRef<'a>(#[serde(with = "super::path")] &'a Path);

    pub fn serialize<S: Serializer>(
        value: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_deref().map(NativeRef).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        Option::<Native>::deserialize(deserializer).map(|value| value.map(|path| path.0))
    }
}

pub(crate) mod path_vec {
    use serde::{Serialize, Serializer};

    use super::*;

    #[derive(Deserialize)]
    struct Native(#[serde(with = "super::path")] PathBuf);
    #[derive(Serialize)]
    struct NativeRef<'a>(#[serde(with = "super::path")] &'a Path);

    pub fn serialize<S: Serializer>(value: &[PathBuf], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(|path| NativeRef(path.as_path())))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<PathBuf>, D::Error> {
        Vec::<Native>::deserialize(deserializer)
            .map(|values| values.into_iter().map(|path| path.0).collect())
    }
}

pub(crate) mod query_text {
    use std::ffi::OsString;

    use super::*;

    pub fn serialize<S: Serializer>(value: &OsString, serializer: S) -> Result<S::Ok, S::Error> {
        path::serialize(Path::new(value), serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<OsString, D::Error> {
        path::deserialize(deserializer).map(PathBuf::into_os_string)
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

#[cfg(test)]
mod path_encoding_tests {
    use super::*;

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Value(#[serde(with = "super::path")] PathBuf);

    #[test]
    fn streamed_native_path_encoding_preserves_wire_format_and_native_names() {
        #[cfg(unix)]
        let unusual = {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_vec(vec![b'a', 0xff, b'\\']))
        };
        #[cfg(windows)]
        let unusual = {
            use std::os::windows::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_wide(&[
                b'a' as u16,
                0xd800,
                b'\\' as u16,
            ]))
        };
        for path in [PathBuf::new(), PathBuf::from("x".repeat(700)), unusual] {
            let encoded = serde_json::to_string(&Value(path.clone())).unwrap();
            let expected = format!(
                "\"{}:{}\"",
                super::path::FORMAT,
                hex::encode(NativePath::new(&path).0)
            );
            assert_eq!(encoded, expected);
            assert_eq!(
                serde_json::from_str::<Value>(&encoded).unwrap(),
                Value(path)
            );
        }
    }
}
