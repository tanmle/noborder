//! How two machines that have never met decide to trust each other.
//!
//! * **PIN**: SPAKE2, so each side proves it knows the PIN without revealing
//!   anything that could be used to search for it. One connection is one guess,
//!   and [`PinGuard`] limits the guesses.
//! * **Approval**: both screens show the same short code and both users confirm
//!   it. The nonces behind the code are committed to before they are revealed,
//!   so a machine in the middle cannot steer the two codes to match.
//!
//! Both cover the two certificates, which are what gets trusted afterwards.

use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use noborder_core::PeerId;
use rand::Rng;
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity as SpakeIdentity, Password, Spake2};

use crate::tls::Fingerprint;

const MAX_WRONG_PINS: u32 = 5;
const PIN_LOCKOUT: Duration = Duration::from_secs(60);

/// A machine as pairing sees it: its id and the certificate it presented.
pub type Party<'a> = (PeerId, &'a Fingerprint);

pub fn generate_pin() -> String {
    format!("{:06}", rand::thread_rng().gen_range(0..1_000_000))
}

fn hash(label: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(label);
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn spake_identity(role: &[u8], (peer_id, fingerprint): Party) -> SpakeIdentity {
    SpakeIdentity::new(&[role, peer_id.0.as_bytes(), fingerprint].concat())
}

/// One side of a PIN exchange that has sent its opening message.
pub struct PinExchange(Spake2<Ed25519Group>);

/// What each side sends to show it arrived at the same secret.
pub struct PinProofs {
    pub client: [u8; 32],
    pub server: [u8; 32],
}

impl PinExchange {
    pub fn client(pin: &str, client: Party, server: Party) -> (Self, Vec<u8>) {
        let (state, message) = Spake2::<Ed25519Group>::start_a(
            &Password::new(pin.as_bytes()),
            &spake_identity(b"client:", client),
            &spake_identity(b"server:", server),
        );
        (Self(state), message)
    }

    pub fn server(pin: &str, client: Party, server: Party) -> (Self, Vec<u8>) {
        let (state, message) = Spake2::<Ed25519Group>::start_b(
            &Password::new(pin.as_bytes()),
            &spake_identity(b"client:", client),
            &spake_identity(b"server:", server),
        );
        (Self(state), message)
    }

    pub fn finish(self, their_message: &[u8]) -> Result<PinProofs> {
        let key = self
            .0
            .finish(their_message)
            .map_err(|_| anyhow!("Malformed PIN exchange"))?;
        Ok(PinProofs {
            client: hash(b"noborder-pin-client:", &[&key]),
            server: hash(b"noborder-pin-server:", &[&key]),
        })
    }
}

pub fn commit(nonce: &[u8; 32]) -> [u8; 32] {
    hash(b"noborder-approval-commit:", &[nonce])
}

/// The code both machines show while the users decide.
pub fn approval_code(
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
    client: Party,
    server: Party,
) -> String {
    let digest = hash(
        b"noborder-approval-code:",
        &[
            client_nonce,
            server_nonce,
            client.0 .0.as_bytes(),
            client.1,
            server.0 .0.as_bytes(),
            server.1,
        ],
    );
    let number = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"));
    format!("{:06}", number % 1_000_000)
}

#[derive(Debug, PartialEq)]
pub enum PinVerdict {
    Correct,
    Wrong,
    /// The PIN was replaced while this attempt was under way.
    Expired,
}

/// This machine's PIN. It works once, and is replaced after a few wrong guesses.
pub struct PinGuard {
    pin: String,
    generation: u64,
    wrong: u32,
    locked_until: Option<Instant>,
}

impl PinGuard {
    pub fn new() -> Self {
        Self { pin: generate_pin(), generation: 0, wrong: 0, locked_until: None }
    }

    pub fn pin(&self) -> &str {
        &self.pin
    }

    pub fn regenerate(&mut self) {
        let old = std::mem::take(&mut self.pin);
        while self.pin.is_empty() || self.pin == old {
            self.pin = generate_pin();
        }
        self.generation += 1;
    }

    /// The PIN to check an attempt against, and the generation to report it
    /// under. `None` while locked after too many wrong PINs.
    pub fn begin(&self, now: Instant) -> Option<(String, u64)> {
        if self.locked_until.is_some_and(|until| now < until) {
            return None;
        }
        Some((self.pin.clone(), self.generation))
    }

    /// Attempts can overlap. Those started under a replaced PIN learn nothing,
    /// so opening many at once buys no extra guesses.
    pub fn finish(&mut self, generation: u64, correct: bool, now: Instant) -> PinVerdict {
        if generation != self.generation {
            return PinVerdict::Expired;
        }
        if correct {
            self.wrong = 0;
            self.regenerate();
            return PinVerdict::Correct;
        }
        self.wrong += 1;
        if self.wrong >= MAX_WRONG_PINS {
            self.wrong = 0;
            self.locked_until = Some(now + PIN_LOCKOUT);
            self.regenerate();
        }
        PinVerdict::Wrong
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(client_pin: &str, server_pin: &str, seen_by_client: &Fingerprint) -> (PinProofs, PinProofs) {
        let (a, b) = (PeerId::new(), PeerId::new());
        let (fa, fb) = ([1; 32], [2; 32]);
        let (client, hello) = PinExchange::client(client_pin, (a, &fa), (b, seen_by_client));
        let (server, reply) = PinExchange::server(server_pin, (a, &fa), (b, &fb));
        (client.finish(&reply).unwrap(), server.finish(&hello).unwrap())
    }

    #[test]
    fn proofs_match_only_with_the_same_pin_and_certificates() {
        let (c, s) = exchange("123456", "123456", &[2; 32]);
        assert_eq!((c.client, c.server), (s.client, s.server));
        assert_ne!(c.client, c.server);

        let (c, s) = exchange("123456", "123457", &[2; 32]);
        assert!(c.client != s.client && c.server != s.server);

        // A machine in the middle shows the client its own certificate.
        let (c, s) = exchange("123456", "123456", &[3; 32]);
        assert!(c.client != s.client && c.server != s.server);
    }

    #[test]
    fn approval_code_depends_on_everything_it_covers() {
        let (a, b) = (PeerId::new(), PeerId::new());
        let code = |n: u8, fb: &Fingerprint| approval_code(&[n; 32], &[8; 32], (a, &[1; 32]), (b, fb));
        assert_eq!(code(7, &[2; 32]), code(7, &[2; 32]));
        assert_eq!(code(7, &[2; 32]).len(), 6);
        let codes: std::collections::HashSet<_> = (0..20).map(|n| code(n, &[2; 32])).collect();
        assert!(codes.len() > 15);
        assert_ne!(
            (0..4).map(|n| code(n, &[2; 32])).collect::<Vec<_>>(),
            (0..4).map(|n| code(n, &[3; 32])).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_pin_works_once() {
        let (mut guard, now) = (PinGuard::new(), Instant::now());
        let (pin, generation) = guard.begin(now).unwrap();
        assert_eq!(guard.finish(generation, true, now), PinVerdict::Correct);
        assert_ne!(guard.pin(), pin);
        assert_eq!(guard.finish(generation, true, now), PinVerdict::Expired);
    }

    #[test]
    fn wrong_pins_replace_the_pin_and_lock_for_a_while() {
        let (mut guard, now) = (PinGuard::new(), Instant::now());
        let (pin, generation) = guard.begin(now).unwrap();
        for _ in 0..MAX_WRONG_PINS {
            assert_eq!(guard.finish(generation, false, now), PinVerdict::Wrong);
        }
        // An attempt opened before the lock gets nothing, even with the right PIN.
        assert_eq!(guard.finish(generation, true, now), PinVerdict::Expired);
        assert_ne!(guard.pin(), pin);
        assert!(guard.begin(now + PIN_LOCKOUT / 2).is_none());
        assert!(guard.begin(now + PIN_LOCKOUT).is_some());
    }
}
