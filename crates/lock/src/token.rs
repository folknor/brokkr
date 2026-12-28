//! The 128-bit tokens of the lock protocol and the entropy they come from.
//!
//! Every token is the same canonical value, lowercase hex of 16 bytes, held
//! in the private `Hex128`; the wrappers keep each role distinct at call
//! sites, and only this module can construct one from raw bytes.

/// 16 bytes from the kernel's entropy source. If the full 16 bytes cannot
/// be read, the caller receives the I/O error. Also the source of brokkr's
/// UUIDs, so it is a peer of the tokens rather than a method of one.
pub fn identity_bytes() -> std::io::Result<[u8; 16]> {
    read_identity(std::fs::File::open("/dev/urandom")?)
}

fn read_identity(mut source: impl std::io::Read) -> std::io::Result<[u8; 16]> {
    let mut bytes = [0; 16];
    source.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A canonical, lowercase 128-bit value shared by the holder and standalone
/// guard.
#[derive(Clone, Eq, Hash, PartialEq)]
struct Hex128(String);

impl Hex128 {
    fn parse(value: &str) -> Option<Self> {
        if value.len() != 32
            || !value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        Some(Self(value.to_owned()))
    }

    fn from_bytes(bytes: &[u8; 16]) -> Self {
        let mut value = String::with_capacity(32);
        for byte in bytes {
            value.push_str(&format!("{byte:02x}"));
        }
        Self(value)
    }

    fn mint() -> std::io::Result<Self> {
        identity_bytes().map(|bytes| Self::from_bytes(&bytes))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

/// The secret capability inherited by a holder's descendants.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct Nonce(Hex128);

impl Nonce {
    pub fn mint() -> Option<Self> {
        // The lock acquisition API reports its own typed entropy refusal.
        Hex128::mint().ok().map(Self)
    }

    pub fn parse(value: &str) -> Option<Self> {
        Hex128::parse(value).map(Self)
    }

    /// Explicitly expose the secret for the child environment that carries it.
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    /// XXH3-128 of the nonce's text, big-endian: the value the holder
    /// publishes and the guard compares.
    pub fn auth_hash(&self) -> AuthHash {
        let bytes = xxhash_rust::xxh3::xxh3_128(self.expose().as_bytes()).to_be_bytes();
        AuthHash(Hex128::from_bytes(&bytes))
    }
}

impl std::fmt::Debug for Nonce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Nonce([redacted])")
    }
}

/// The non-secret value published in the lock record for a capability.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct AuthHash(Hex128);

impl AuthHash {
    pub fn parse(value: &str) -> Option<Self> {
        Hex128::parse(value).map(Self)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::fmt::Debug for AuthHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AuthHash").field(&self.as_str()).finish()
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
    pub fn try_mint() -> std::io::Result<Self> {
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

/// A waiter's queue record is named by the acquisition it waits for.
impl From<&AcqId> for RunToken {
    fn from(id: &AcqId) -> Self {
        Self(id.0.clone())
    }
}

impl std::fmt::Debug for RunToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RunToken").field(&self.as_str()).finish()
    }
}

#[cfg(test)]
mod tests {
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
