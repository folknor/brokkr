//! Git identity and cleanliness shared with the build script and ELF reader.

/// Fixed display width. Persist full IDs when a prefix could collide.
pub(crate) const SHORT_HASH_LEN: usize = 9;

pub(crate) fn valid_object_id(id: &[u8]) -> bool {
    matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit)
}

/// Abbreviate an already validated full Git object ID.
pub(crate) fn short_commit(id: &str) -> &str {
    &id[..SHORT_HASH_LEN]
}

pub(crate) enum Cleanliness<E> {
    Clean,
    Dirty,
    Unknown(E),
}

impl<E> Cleanliness<E> {
    pub(crate) fn from_dirty(dirty: bool) -> Self {
        if dirty { Self::Dirty } else { Self::Clean }
    }

    pub(crate) fn suffix(&self) -> &str {
        match self {
            Self::Clean => "",
            Self::Dirty => "-dirty",
            Self::Unknown(_) => "-unknown",
        }
    }
}
