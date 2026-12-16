use super::*;
mod v2_vectors;

#[test]
fn signed_preimages_match_independent_cbor_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("vectors/wire.json")).unwrap();
    let hex = |value: &[u8]| {
        value
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let synthetic_identity = |scalar: u8| {
        let mut bytes = [0_u8; 32];
        bytes[31] = scalar;
        SigningKey::from_slice(&bytes).unwrap()
    };
    let mut pairing = Pairing {
        device_id: Uuid::from_u128(1),
        grant_id: Uuid::from_u128(2),
        revocation_epoch: 0,
        host_key: *synthetic_identity(1).verifying_key(),
        device_key: *synthetic_identity(2).verifying_key(),
        noise_key: std::array::from_fn(|index| index as u8),
    };
    assert_eq!(
        hex(pairing.host_key.to_sec1_point(false).as_bytes()),
        vectors["hostPublic"].as_str().unwrap()
    );
    assert_eq!(
        hex(pairing.device_key.to_sec1_point(false).as_bytes()),
        vectors["devicePublic"].as_str().unwrap()
    );
    for case in vectors["bindingAndProofs"].as_array().unwrap() {
        pairing.revocation_epoch = case["epoch"].as_u64().unwrap();
        assert_eq!(
            hex(&pairing.binding_bytes().unwrap()),
            case["binding"].as_str().unwrap()
        );
        for (role, name) in [("host", "hostProof"), ("device", "deviceProof")] {
            assert_eq!(
                hex(&pairing.proof(role, &[3; 32], &[4; 32], &[5; 32]).unwrap()),
                case[name].as_str().unwrap()
            );
        }
    }
    let context = std::array::from_fn(|index| (index + 32) as u8);
    for (direct, name) in [(true, "direct"), (false, "relay")] {
        assert_eq!(
            hex(&prologue(&context, direct).unwrap()),
            vectors["prologues"][name].as_str().unwrap()
        );
    }
}

#[test]
fn v2_signed_preimages_bind_generation_host_floor_and_room() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("vectors/wire-v2.json")).unwrap();
    let scalar = |n: u8| {
        let mut b = [0; 32];
        b[31] = n;
        SigningKey::from_slice(&b).unwrap()
    };
    let pairing = Pairing {
        device_id: Uuid::from_u128(1),
        grant_id: Uuid::from_u128(2),
        revocation_epoch: 3,
        host_key: *scalar(1).verifying_key(),
        device_key: *scalar(2).verifying_key(),
        noise_key: std::array::from_fn(|i| i as u8),
    };
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    for case in vectors["possessionProofs"].as_array().unwrap() {
        for (role, field) in [("host", "hostProof"), ("device", "deviceProof")] {
            assert_eq!(
                hex(&pairing
                    .proof_v2(
                        role,
                        &[3; 32],
                        &[4; 32],
                        &[5; 32],
                        routing::HostProof {
                            generation: case["generation"].as_u64().unwrap(),
                            host_floor: case["hostFloor"].as_u64().unwrap(),
                            counter: case["counter"].as_u64().unwrap()
                        }
                    )
                    .unwrap()),
                case[field].as_str().unwrap(),
                "{case}"
            );
        }
    }
}

#[test]
fn platform_signatures_are_checked_before_transmission() {
    struct BrokenSigner(SigningKey);
    impl DeviceSigner for BrokenSigner {
        fn public_key(&self) -> &VerifyingKey {
            self.0.verifying_key()
        }

        fn sign_bytes(&self, _: &[u8]) -> Result<[u8; 64]> {
            self.0.sign_bytes(b"different preimage")
        }
    }

    let key = SigningKey::from_slice(&[7; 32]).unwrap();
    let bytes = b"possession preimage";
    let pinned = *key.verifying_key();
    let proof = device_proof(&key, &pinned, bytes).unwrap();
    assert_eq!(proof.as_slice(), sign(&key, bytes));
    assert!(device_proof(&BrokenSigner(key), &pinned, bytes).is_err());
}
