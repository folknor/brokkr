// The minting half of the lock protocol tokens, plus the identities only the
// holder side uses. `include!`d by `lockfile` into the same module as
// `lock_probe.rs` (so it shares `Hex128`'s private constructor), and NOT by the
// standalone `brokkr-rustc-guard`, which only parses a nonce and compares its
// hash - everything here would be dead code there. `//` comments, not `//!`,
// for the same `include!` reason as `lock_probe.rs`.

fn read_identity(mut source: impl std::io::Read) -> std::io::Result<[u8; 16]> {
    let mut bytes = [0; 16];
    source.read_exact(&mut bytes)?;
    Ok(bytes)
}

impl Hex128 {
    fn mint() -> std::io::Result<Self> {
        RunToken::identity_bytes().map(|bytes| Self::from_bytes(&bytes))
    }
}

impl Nonce {
    pub fn mint() -> Option<Self> {
        // The lock acquisition API reports its own typed entropy refusal.
        Hex128::mint().ok().map(Self)
    }
}

/// Public identity for one lock acquisition and its control socket.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct AcqId(Hex128);

impl AcqId {
    pub fn mint() -> Option<Self> {
        Hex128::mint().ok().map(Self)
    }

    pub fn parse(value: &str) -> Option<Self> {
        Hex128::parse(value).map(Self)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::fmt::Debug for AcqId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AcqId").field(&self.as_str()).finish()
    }
}

/// Public token for runs and token-named entries such as leases and queue records.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct RunToken(Hex128);

impl RunToken {
    /// The brokkr process's source for 128-bit identities. If the full 16
    /// bytes cannot be read, the caller receives the I/O error.
    pub(crate) fn identity_bytes() -> std::io::Result<[u8; 16]> {
        read_identity(std::fs::File::open("/dev/urandom")?)
    }

    pub(crate) fn try_mint() -> std::io::Result<Self> {
        Hex128::mint().map(Self)
    }

    /// Existing callers map entropy failure to their own domain errors.
    pub fn mint() -> Option<Self> {
        Self::try_mint().ok()
    }

    pub fn parse(value: &str) -> Option<Self> {
        Hex128::parse(value).map(Self)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::fmt::Debug for RunToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RunToken").field(&self.as_str()).finish()
    }
}

#[cfg(test)]
mod token_tests {
    use super::*;

    #[test]
    fn an_identity_requires_all_sixteen_bytes() -> std::io::Result<()> {
        let sample = [0xab; 16];
        let bytes = read_identity(sample.as_slice())?;
        let id = Hex128::from_bytes(&bytes);
        assert_eq!(id.as_str(), "abababababababababababababababab");
        let parsed = RunToken::parse(id.as_str());
        assert_eq!(parsed.as_ref().map(RunToken::as_str), Some(id.as_str()));
        assert!(matches!(
            read_identity(&sample[..15]),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        Ok(())
    }
}
