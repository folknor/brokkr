//! Pre-run host checks and content-digest support.

pub mod digest;

pub use digest::{
    FileDigest, PathDigest, TreeDigestVersion, Xxh128, bytes_digest, cached_path_digest,
    compute_file_digest,
};
