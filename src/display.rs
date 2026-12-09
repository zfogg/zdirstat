use crate::{
    snapshot::Bytes,
    util::format::{ByteUnits, format_byte_measure, format_pretty_bytes},
};

pub(crate) fn size(value: u128) -> String {
    format_pretty_bytes(value, ByteUnits::Iec)
}

pub(crate) fn bytes(value: Bytes) -> String {
    format_byte_measure(value, ByteUnits::Iec)
}
