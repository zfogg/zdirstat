use crate::snapshot::{ByteSizes, Bytes};

pub(crate) fn incomplete(bytes: ByteSizes) -> ByteSizes {
    let partial = |value| match value {
        Bytes::Known(bytes) => Bytes::Partial(bytes),
        _ => value,
    };
    ByteSizes {
        apparent: partial(bytes.apparent),
        allocated: partial(bytes.allocated),
    }
}

pub(crate) fn sum(left: Bytes, right: Bytes) -> Bytes {
    match (left, right) {
        (Bytes::Known(a), Bytes::Known(b)) => a
            .checked_add(b)
            .map_or(Bytes::Partial(u64::MAX), Bytes::Known),
        (Bytes::Unknown, Bytes::Unknown) => Bytes::Unknown,
        (Bytes::Unknown, Bytes::Known(bytes) | Bytes::Partial(bytes))
        | (Bytes::Known(bytes) | Bytes::Partial(bytes), Bytes::Unknown) => Bytes::Partial(bytes),
        (Bytes::Partial(a), Bytes::Partial(b) | Bytes::Known(b))
        | (Bytes::Known(a), Bytes::Partial(b)) => Bytes::Partial(a.saturating_add(b)),
    }
}
