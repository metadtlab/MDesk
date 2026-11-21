//! Optional password authentication v2. Old Hash/LoginRequest fields are intact.
//! The password is sealed to a fresh host key, signed by the already verified
//! host identity. It is never sent as plaintext, even inside the legacy stream.
use crate::{
    credentials::{Secret, MAX_PASSWORD_BYTES},
    message_proto::Hash,
    ResultType,
};
use sodiumoxide::crypto::{box_, sealedbox, sign};

pub struct HostAuth {
    public: box_::PublicKey,
    secret: box_::SecretKey,
}

fn transcript(hash: &Hash) -> Vec<u8> {
    // Length-delimited encoding; signature binds the ephemeral key and the
    // existing salt/challenge without changing what old clients calculate.
    let mut out = b"MDesk/password-auth/v2\0".to_vec();
    for value in [
        hash.salt.as_bytes(),
        hash.challenge.as_bytes(),
        hash.credential_public_key.as_ref(),
    ] {
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value);
    }
    out
}

impl HostAuth {
    pub fn new(hash: &mut Hash, identity_secret: &[u8]) -> Option<Self> {
        crate::tcp::init_sodium().ok()?;
        let identity = sign::SecretKey::from_slice(identity_secret)?;
        let (public, secret) = box_::gen_keypair();
        hash.credential_public_key = public.0.to_vec().into();
        hash.credential_signature = sign::sign_detached(&transcript(hash), &identity)
            .as_ref()
            .to_vec()
            .into();
        Some(Self { public, secret })
    }

    pub fn open(&self, encrypted: &[u8]) -> ResultType<Secret> {
        if encrypted.len() > MAX_PASSWORD_BYTES + sealedbox::SEALBYTES {
            anyhow::bail!("credential message too large");
        }
        let password = Secret(
            sealedbox::open(encrypted, &self.public, &self.secret)
                .map_err(|_| anyhow::anyhow!("invalid credential proof"))?,
        );
        if password.0.is_empty() {
            anyhow::bail!("empty credential proof");
        }
        Ok(password)
    }
}

/// None means old peer, no typed password, or no authenticated host identity.
/// A malformed advertised capability is an error, never a silent downgrade.
pub fn seal(
    password: &[u8],
    hash: &Hash,
    authenticated_identity: Option<&[u8]>,
) -> ResultType<Option<Vec<u8>>> {
    if password.is_empty() || authenticated_identity.is_none() {
        return Ok(None);
    }
    if hash.credential_public_key.is_empty() && hash.credential_signature.is_empty() {
        return Ok(None);
    }
    if password.len() > MAX_PASSWORD_BYTES {
        anyhow::bail!("password too long");
    }
    let identity = sign::PublicKey::from_slice(authenticated_identity.unwrap())
        .ok_or_else(|| anyhow::anyhow!("invalid host identity"))?;
    let signature = sign::Signature::from_bytes(&hash.credential_signature)
        .map_err(|_| anyhow::anyhow!("invalid credential capability signature"))?;
    if !sign::verify_detached(&signature, &transcript(hash), &identity) {
        anyhow::bail!("credential capability identity verification failed");
    }
    let public = box_::PublicKey::from_slice(&hash.credential_public_key)
        .ok_or_else(|| anyhow::anyhow!("invalid credential capability key"))?;
    Ok(Some(sealedbox::seal(password, &public)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn v2_is_bound_to_identity_and_connection_and_old_peer_still_works() {
        crate::tcp::init_sodium().unwrap();
        let (pk, sk) = sign::gen_keypair();
        let mut hash = Hash {
            salt: "unchanged-salt".into(),
            challenge: "old-challenge".into(),
            ..Default::default()
        };
        assert!(seal(b"test", &hash, Some(&pk.0)).unwrap().is_none());
        let host = HostAuth::new(&mut hash, &sk.0).unwrap();
        assert!(seal(b"", &hash, Some(&pk.0)).unwrap().is_none()); // remembered SHA only
        assert!(seal(b"test", &hash, None).unwrap().is_none()); // unverified direct-IP host
        let encrypted = seal(b"test", &hash, Some(&pk.0)).unwrap().unwrap();
        assert_eq!(host.open(&encrypted).unwrap().0, b"test");
        let mut bad = encrypted.clone();
        bad[0] ^= 1;
        assert!(host.open(&bad).is_err());
        let mut next_hash = hash.clone();
        let next_host = HostAuth::new(&mut next_hash, &sk.0).unwrap();
        assert!(next_host.open(&encrypted).is_err());
        hash.salt.push('x');
        assert!(seal(b"test", &hash, Some(&pk.0)).is_err());
    }
}
