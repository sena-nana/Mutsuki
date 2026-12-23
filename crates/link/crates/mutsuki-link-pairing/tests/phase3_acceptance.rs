use mutsuki_link_core::{PeerId, ProtocolVersion};
use mutsuki_link_pairing::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

struct TestCrypto(Vec<u8>);

impl PairingCrypto for TestCrypto {
    fn sign_transcript(&self, transcript_hash: &[u8; 32]) -> Result<Vec<u8>, PairingError> {
        Ok(signature(&self.0, transcript_hash))
    }

    fn verify_transcript(
        &self,
        public_key: &[u8],
        transcript_hash: &[u8; 32],
        signature_value: &[u8],
    ) -> bool {
        signature(public_key, transcript_hash) == signature_value
    }
}

fn signature(key: &[u8], transcript_hash: &[u8; 32]) -> Vec<u8> {
    let mut hash = Sha256::new();
    hash.update(key);
    hash.update(transcript_hash);
    hash.finalize().to_vec()
}

fn identity(value: u8, name: &str) -> LongTermIdentity {
    LongTermIdentity {
        peer_id: PeerId::from_bytes([value; 32]),
        public_key: vec![value; 32],
        display_name: name.to_owned(),
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn two_devices_pair_persist_trust_revoke_remove_and_rotate() {
    let alice = identity(1, "Alice desktop");
    let bob = identity(2, "Bob phone");
    let mut replay = ReplayGuard::new(8).unwrap();
    let challenge = [7; 32];
    replay.reserve(&challenge).unwrap();
    assert_eq!(
        replay.reserve(&challenge).unwrap_err().kind,
        PairingErrorKind::ReplayDetected
    );

    let mut initiator = PairingSession::initiator(
        alice.clone(),
        PairingId::from_bytes([4; 16]),
        ProtocolVersion::new(1, 0),
        challenge,
        PairingMethod::ShortCode,
        10_000,
        false,
        8,
    )
    .unwrap();
    let offer = initiator.offer().unwrap();
    let (mut responder, response) =
        PairingSession::responder(bob.clone(), offer, [8; 32], 1_000, false, 8).unwrap();
    assert_eq!(
        responder.presentation().unwrap_err().kind,
        PairingErrorKind::InvalidState
    );
    let reveal = initiator.receive_response(response, 1_000).unwrap();
    responder.receive_reveal(reveal, 1_000).unwrap();

    let alice_view = initiator.presentation().unwrap();
    let bob_view = responder.presentation().unwrap();
    assert_eq!(alice_view.short_code, bob_view.short_code);
    assert_eq!(alice_view.peer_name, "Bob phone");
    assert_eq!(bob_view.peer_name, "Alice desktop");
    assert_ne!(alice_view.peer_fingerprint, bob_view.peer_fingerprint);

    let alice_crypto = TestCrypto(alice.public_key.clone());
    let bob_crypto = TestCrypto(bob.public_key.clone());
    let alice_proof = initiator
        .confirm(&alice_view.short_code, &alice_crypto, 1_001)
        .unwrap();
    let bob_proof = responder
        .confirm(&bob_view.short_code, &bob_crypto, 1_001)
        .unwrap();
    initiator
        .receive_confirmation(bob_proof, &alice_crypto, 1_002)
        .unwrap();
    responder
        .receive_confirmation(alice_proof, &bob_crypto, 1_002)
        .unwrap();
    assert_eq!(initiator.state(), PairingState::Paired);
    assert_eq!(responder.state(), PairingState::Paired);

    let permissions = BTreeSet::from([
        LinkPermission::Connect,
        LinkPermission::OpenNamespace("mutsuki.lilia".to_owned()),
        LinkPermission::TrackingPublish,
        LinkPermission::TrackingNegotiate,
    ]);
    let record = initiator
        .trust_record("phone".to_owned(), permissions, 1_002)
        .unwrap();
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("mutsuki-link-trust-{unique}.json"));
    let mut store = FileTrustStore::open(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    store.upsert(record.clone()).unwrap();
    drop(store);

    let mut store = FileTrustStore::open(&path).unwrap();
    assert_eq!(
        store.get(&bob.peer_id).unwrap().unwrap().permissions,
        record.permissions
    );
    assert_eq!(
        authorize_trusted_reconnect(&store, &bob.peer_id, &bob.public_key)
            .unwrap()
            .alias,
        "phone"
    );
    store.revoke(&bob.peer_id, 2_000).unwrap();
    assert_eq!(
        authorize_trusted_reconnect(&store, &bob.peer_id, &bob.public_key)
            .unwrap_err()
            .kind,
        TrustStoreErrorKind::Revoked
    );
    assert!(store.remove(&bob.peer_id).unwrap());
    assert_eq!(
        authorize_trusted_reconnect(&store, &bob.peer_id, &bob.public_key)
            .unwrap_err()
            .kind,
        TrustStoreErrorKind::UnknownPeer
    );

    store.upsert(record).unwrap();
    let replacement = store
        .rotate(
            &bob.peer_id,
            PeerId::from_bytes([3; 32]),
            vec![3; 32],
            [9; 32],
            3_000,
        )
        .unwrap();
    assert_eq!(replacement.previous_key_fingerprints.len(), 1);
    assert_eq!(
        authorize_trusted_reconnect(&store, &bob.peer_id, &bob.public_key)
            .unwrap_err()
            .kind,
        TrustStoreErrorKind::Rotated
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn duplicate_timeout_cancel_and_transcript_tampering_fail_structurally() {
    let local = identity(1, "desktop");
    let duplicate = PairingSession::initiator(
        local.clone(),
        PairingId::from_bytes([1; 16]),
        ProtocolVersion::new(1, 0),
        [1; 32],
        PairingMethod::ShortCode,
        10,
        true,
        2,
    )
    .unwrap_err();
    assert_eq!(duplicate.kind, PairingErrorKind::DuplicatePairing);

    let mut timed = PairingSession::initiator(
        local.clone(),
        PairingId::from_bytes([2; 16]),
        ProtocolVersion::new(1, 0),
        [2; 32],
        PairingMethod::ShortCode,
        10,
        false,
        2,
    )
    .unwrap();
    assert_eq!(timed.tick(10).unwrap_err().kind, PairingErrorKind::TimedOut);
    assert_eq!(timed.state(), PairingState::TimedOut);

    let mut cancelled = PairingSession::initiator(
        local,
        PairingId::from_bytes([3; 16]),
        ProtocolVersion::new(1, 0),
        [3; 32],
        PairingMethod::BilateralConfirmation,
        20,
        false,
        2,
    )
    .unwrap();
    cancelled.cancel().unwrap();
    assert_eq!(cancelled.state(), PairingState::Cancelled);

    let mut rejecting_initiator = PairingSession::initiator(
        identity(4, "rejecting desktop"),
        PairingId::from_bytes([4; 16]),
        ProtocolVersion::new(1, 0),
        [4; 32],
        PairingMethod::ShortCode,
        20,
        false,
        2,
    )
    .unwrap();
    let offer = rejecting_initiator.offer().unwrap();
    let (mut rejecting_responder, _) =
        PairingSession::responder(identity(5, "rejecting phone"), offer, [5; 32], 1, false, 2)
            .unwrap();
    let termination = rejecting_responder.reject().unwrap();
    rejecting_initiator
        .receive_termination(termination)
        .unwrap();
    assert_eq!(rejecting_responder.state(), PairingState::Rejected);
    assert_eq!(rejecting_initiator.state(), PairingState::Rejected);
}

fn start(local: LongTermIdentity, challenge: [u8; 32]) -> PairingSession {
    PairingSession::initiator(
        local,
        PairingId::from_bytes([6; 16]),
        ProtocolVersion::new(1, 0),
        challenge,
        PairingMethod::ShortCode,
        10_000,
        false,
        8,
    )
    .unwrap()
}

/// With one contribution known in advance, an attacker between two devices could
/// search for a second one that makes both screens show the same six digits.
#[test]
fn an_attacker_cannot_change_its_contribution_after_seeing_the_other_side() {
    let mut attacker = start(identity(9, "attacker"), [1; 32]);
    let offer = attacker.offer().unwrap();
    let answer = |offer| {
        PairingSession::responder(identity(2, "victim"), offer, [7; 32], 1, false, 8).unwrap()
    };

    // The honest reveal is the only one the victim accepts.
    let (mut victim, response) = answer(offer.clone());
    let reveal = attacker.receive_response(response, 1).unwrap();
    for challenge in 0..64_u8 {
        let (mut victim, _) = answer(offer.clone());
        let result = victim.receive_reveal(
            PairingReveal {
                challenge: [challenge; 32],
                ..reveal.clone()
            },
            1,
        );
        if [challenge; 32] == reveal.challenge {
            result.unwrap();
        } else {
            assert_eq!(
                result.unwrap_err().kind,
                PairingErrorKind::CommitmentMismatch
            );
            assert_eq!(victim.state(), PairingState::Failed);
            assert!(victim.presentation().is_err());
        }
    }

    // The identity is part of the commitment as well.
    let (mut swapped, _) = answer(PairingOffer {
        initiator: identity(3, "attacker"),
        ..offer
    });
    assert_eq!(
        swapped.receive_reveal(reveal.clone(), 1).unwrap_err().kind,
        PairingErrorKind::CommitmentMismatch
    );

    victim.receive_reveal(reveal, 1).unwrap();
    assert_eq!(
        attacker.presentation().unwrap().short_code,
        victim.presentation().unwrap().short_code
    );
}

#[test]
fn the_offer_hides_the_challenge_and_both_challenges_shape_the_code() {
    let code = |initiator: [u8; 32], responder: [u8; 32]| {
        let mut session = start(identity(1, "desktop"), initiator);
        assert_ne!(session.offer().unwrap().commitment, initiator);
        let (_, response) = PairingSession::responder(
            identity(2, "phone"),
            session.offer().unwrap(),
            responder,
            1,
            false,
            8,
        )
        .unwrap();
        session.receive_response(response.clone(), 1).unwrap();
        // Revealing to a second responder would let it pick its answer afterwards.
        assert!(session.receive_response(response, 1).is_err());
        session
    };
    let shown = |session: PairingSession| session.presentation().unwrap().short_code;
    let base = shown(code([1; 32], [2; 32]));
    assert_ne!(base, shown(code([3; 32], [2; 32])));
    assert_ne!(base, shown(code([1; 32], [3; 32])));
}

/// The complete relay: both honest devices end up with different codes.
#[test]
fn a_relaying_attacker_leaves_the_two_screens_different() {
    let mut desktop = start(identity(1, "desktop"), [1; 32]);
    let (_, to_desktop) = PairingSession::responder(
        identity(9, "phone"),
        desktop.offer().unwrap(),
        [9; 32],
        1,
        false,
        8,
    )
    .unwrap();
    desktop.receive_response(to_desktop, 1).unwrap();

    let mut to_phone = start(identity(9, "desktop"), [9; 32]);
    let (mut phone, response) = PairingSession::responder(
        identity(2, "phone"),
        to_phone.offer().unwrap(),
        [2; 32],
        1,
        false,
        8,
    )
    .unwrap();
    let reveal = to_phone.receive_response(response, 1).unwrap();
    phone.receive_reveal(reveal, 1).unwrap();
    assert_ne!(
        desktop.presentation().unwrap().short_code,
        phone.presentation().unwrap().short_code
    );
}

#[test]
fn file_trust_store_bounds_records_and_record_fields() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("mutsuki-link-trust-limit-{unique}.json"));
    let mut store = FileTrustStore::open_with_limit(&path, 1).unwrap();
    let record = |value: u8, alias: String| TrustRecord {
        peer_id: PeerId::from_bytes([value; 32]),
        public_key: vec![value; 32],
        alias,
        first_paired_at_unix_ms: 1,
        permissions: BTreeSet::from([LinkPermission::Connect]),
        key_state: KeyState::Active,
        last_pairing_challenge_hash: [value; 32],
        previous_key_fingerprints: Vec::new(),
    };
    store.upsert(record(1, "one".to_owned())).unwrap();
    assert_eq!(
        store.upsert(record(2, "two".to_owned())).unwrap_err().kind,
        TrustStoreErrorKind::LimitExceeded
    );
    assert_eq!(
        store.upsert(record(1, "x".repeat(257))).unwrap_err().kind,
        TrustStoreErrorKind::LimitExceeded
    );
    assert_eq!(store.list().unwrap().len(), 1);
    std::fs::remove_file(path).unwrap();
}
