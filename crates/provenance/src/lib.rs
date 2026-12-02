//! Git identity and cleanliness shared by brokkr's Git code, the build stamp
//! reader and the root build script.

/// Fixed display width. Persist full IDs when a prefix could collide.
pub const SHORT_HASH_LEN: usize = 9;

pub fn valid_object_id(id: &[u8]) -> bool {
    matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit)
}

/// Abbreviate an already validated full Git object ID.
pub fn short_commit(id: &str) -> &str {
    &id[..SHORT_HASH_LEN]
}

pub enum Cleanliness<E> {
    Clean,
    Dirty,
    Unknown(E),
}

impl<E> Cleanliness<E> {
    pub fn from_dirty(dirty: bool) -> Self {
        if dirty { Self::Dirty } else { Self::Clean }
    }

    pub fn suffix(&self) -> &str {
        match self {
            Self::Clean => "",
            Self::Dirty => "-dirty",
            Self::Unknown(_) => "-unknown",
        }
    }
}
