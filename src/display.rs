use crate::{
    snapshot::Bytes,
    util::format::{ByteUnits, format_byte_measure},
};

pub(crate) fn bytes(value: Bytes) -> String {
    format_byte_measure(value, ByteUnits::Iec)
}
