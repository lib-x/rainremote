//! Login over a caller-provided, server-authenticated encrypted channel. Never use 0-RTT.
use crate::{
    Error, Peer,
    proto::{Login, LoginMethod},
};
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use std::fmt;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

impl Drop for Login {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

/// One login attempt. Debug output is redacted. Wire bytes still require protection.
pub struct Credentials {
    method: LoginMethod,
    pub(crate) login: Login,
}
impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials([redacted])")
    }
}
impl Credentials {
    /// Use an opaque bearer token (not the HTTP `Bearer ` prefix).
    ///
    /// # Errors
    /// Rejects empty or oversized tokens.
    pub fn token(token: impl Into<Vec<u8>>) -> Result<Self, Error> {
        Self::new(
            LoginMethod::Bearer,
            Login {
                username: String::new(),
                secret: token.into(),
            },
        )
    }
    /// Use an optional account name and an application password, never an OS unlock password.
    ///
    /// # Errors
    /// Rejects empty or oversized secrets and malformed account names.
    pub fn password(
        username: impl Into<String>,
        secret: impl Into<Vec<u8>>,
    ) -> Result<Self, Error> {
        Self::new(
            LoginMethod::Password,
            Login {
                username: username.into(),
                secret: secret.into(),
            },
        )
    }
    pub(crate) fn new(method: LoginMethod, login: Login) -> Result<Self, Error> {
        if method == LoginMethod::Unspecified
            || !(1..=4096).contains(&login.secret.len())
            || login.username.len() > 256
            || login.username.chars().any(char::is_control)
            || (method == LoginMethod::Bearer && !login.username.is_empty())
        {
            return Err(Error::Denied);
        }
        Ok(Self { method, login })
    }
    /// Method confirmed on this connection.
    #[must_use]
    pub fn method(&self) -> LoginMethod {
        self.method
    }
    /// Untrusted account name, empty for bearer tokens.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.login.username
    }
    /// Untrusted secret for verification only. Do not log or retain it.
    #[must_use]
    pub fn secret(&self) -> &[u8] {
        &self.login.secret
    }
}

/// Local authentication policy. Only called on the host, once per login, before platform open.
/// Return a trusted grant, **never** a grant inferred from a client role or user name alone.
/// Run expensive checks on a bounded worker and rate-limit attempts across connections.
/// For asynchronous identity providers, authenticate outside RRP and use [`crate::Host::accept`].
pub trait Authenticator {
    /// Supported login methods. Never return true for `Unspecified`.
    fn supports(&self, method: LoginMethod) -> bool;
    /// Verify one attempt. Return `None` on denial, timeout or provider failure.
    fn authenticate(&mut self, credentials: &Credentials) -> Option<Peer>;
    /// Check cached revocation state, without blocking. A denial ends the entire session.
    fn still_valid(&self, _peer: &Peer) -> bool {
        true
    }
}

/// A single high-entropy, pre-provisioned bearer secret. For expiring per-user tokens,
/// implement [`Authenticator`] to consult a local token store instead.
#[derive(Clone)]
pub struct BearerToken {
    expected: Zeroizing<Vec<u8>>,
    grant: Peer,
}
impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken([redacted])")
    }
}
impl BearerToken {
    /// Bind a random secret to a specific grant. Provision at least 128 bits of entropy.
    ///
    /// # Errors
    /// Requires 16–4096 bytes; length alone is not an entropy check.
    pub fn new(token: impl Into<Vec<u8>>, grant: Peer) -> Result<Self, Error> {
        let expected = Zeroizing::new(token.into());
        if !(16..=4096).contains(&expected.len()) {
            return Err(Error::Denied);
        }
        Ok(Self { expected, grant })
    }
}
impl Authenticator for BearerToken {
    fn supports(&self, method: LoginMethod) -> bool {
        method == LoginMethod::Bearer
    }
    fn authenticate(&mut self, c: &Credentials) -> Option<Peer> {
        (self.supports(c.method()) && bool::from(self.expected.as_slice().ct_eq(c.secret())))
            .then(|| self.grant.clone())
    }
}

/// Verify a shared application password against a locally provisioned Argon2id PHC hash.
/// The user name must be empty. For named accounts implement [`Authenticator`].
#[derive(Clone)]
pub struct FixedPassword {
    hash: Zeroizing<String>,
    grant: Peer,
}
impl fmt::Debug for FixedPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FixedPassword([redacted])")
    }
}
impl FixedPassword {
    /// Accept trusted Argon2id v19 PHC records (19–256 MiB, 2–10 passes, 1–16 lanes).
    /// Use a fresh random salt of at least 16 bytes when provisioning each password.
    ///
    /// # Errors
    /// Rejects plaintext, missing output, unsupported algorithms and unsafe work factors.
    pub fn from_phc(hash: impl Into<String>, grant: Peer) -> Result<Self, Error> {
        let hash = Zeroizing::new(hash.into());
        let record = PasswordHash::new(&hash).map_err(|_| Error::Denied)?;
        if record.algorithm.as_str() != "argon2id"
            || record.version != Some(19)
            || record.hash.is_none()
            || !record
                .salt
                .is_some_and(|salt| salt.decode_b64(&mut [0u8; 64]).is_ok_and(|b| b.len() >= 16))
            || !matches!(record.params.get_decimal("m"), Some(19_456..=262_144))
            || !matches!(record.params.get_decimal("t"), Some(2..=10))
            || !matches!(record.params.get_decimal("p"), Some(1..=16))
        {
            return Err(Error::Denied);
        }
        Ok(Self { hash, grant })
    }
}
impl Authenticator for FixedPassword {
    fn supports(&self, method: LoginMethod) -> bool {
        method == LoginMethod::Password
    }
    fn authenticate(&mut self, c: &Credentials) -> Option<Peer> {
        if !self.supports(c.method()) || !c.username().is_empty() {
            return None;
        }
        let record = PasswordHash::new(&self.hash).ok()?;
        Argon2::default()
            .verify_password(c.secret(), &record)
            .ok()?;
        Some(self.grant.clone())
    }
}
