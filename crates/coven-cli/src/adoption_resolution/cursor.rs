//! Authenticated scan position. A cursor grants no transport authority.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chacha20poly1305::{
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload},
    ChaCha20Poly1305, Nonce,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{store::AuthorityState, BindingSelector, ResolutionError};

const AAD: &[u8] = b"coven:psyche:adoption-resolution:cursor:v1";
const INVALID: ResolutionError = ResolutionError::Invalid("cursor");

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Position {
    version: u8,
    authority: String,
    selector: [u8; 32],
    high_water: i64,
    after: i64,
}

fn selector_digest(selector: &BindingSelector) -> Result<[u8; 32], ResolutionError> {
    // Struct field order is fixed; exact string bytes and the nullable parent
    // participate. The cursor cannot be repurposed for another selector.
    let bytes = serde_json::to_vec(selector).map_err(|_| ResolutionError::Store)?;
    Ok(Sha256::digest(bytes).into())
}

fn valid_bounds(high_water: i64, after: i64) -> bool {
    high_water > 0 && after > 0 && after <= high_water
}

pub fn encode_cursor(
    state: &AuthorityState,
    selector: &BindingSelector,
    high_water: i64,
    after: i64,
) -> Result<String, ResolutionError> {
    if !valid_bounds(high_water, after) {
        return Err(INVALID);
    }
    let plaintext = serde_json::to_vec(&Position {
        version: 1,
        authority: state.id.clone(),
        selector: selector_digest(selector)?,
        high_water,
        after,
    })
    .map_err(|_| ResolutionError::Store)?;
    if plaintext.len() > 1024 {
        return Err(ResolutionError::Store);
    }
    let cipher =
        ChaCha20Poly1305::new_from_slice(&state.cursor_key).map_err(|_| ResolutionError::Store)?;
    let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: &plaintext,
                aad: AAD,
            },
        )
        .map_err(|_| ResolutionError::Store)?;
    let mut wire = Vec::with_capacity(1 + nonce.len() + ciphertext.len());
    wire.push(1);
    wire.extend_from_slice(&nonce);
    wire.extend_from_slice(&ciphertext);
    let encoded = URL_SAFE_NO_PAD.encode(wire);
    if encoded.len() > 2048 {
        return Err(ResolutionError::Store);
    }
    Ok(encoded)
}

pub fn decode_cursor(
    state: &AuthorityState,
    selector: &BindingSelector,
    encoded: &str,
) -> Result<(i64, i64), ResolutionError> {
    if encoded.len() > 2048 {
        return Err(INVALID);
    }
    let wire = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| INVALID)?;
    if wire.len() < 1 + 12 + 16 || wire[0] != 1 || URL_SAFE_NO_PAD.encode(&wire) != encoded {
        return Err(INVALID);
    }
    let cipher = ChaCha20Poly1305::new_from_slice(&state.cursor_key).map_err(|_| INVALID)?;
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&wire[1..13]),
            Payload {
                msg: &wire[13..],
                aad: AAD,
            },
        )
        .map_err(|_| INVALID)?;
    if plaintext.len() > 1024 {
        return Err(INVALID);
    }
    let position: Position = serde_json::from_slice(&plaintext).map_err(|_| INVALID)?;
    if position.version != 1
        || position.authority != state.id
        || position.selector != selector_digest(selector)?
        || !valid_bounds(position.high_water, position.after)
    {
        return Err(INVALID);
    }
    Ok((position.high_water, position.after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_malformed_positions_and_wrong_aad_are_refused() {
        let state = AuthorityState {
            id: "11111111-1111-4111-8111-111111111111".to_owned(),
            cursor_key: rand::random(),
            continuity_ready: true,
        };
        let selector = BindingSelector {
            principal_ref: "p".to_owned(),
            project_digest: format!("sha256:{}", "b".repeat(64)),
            graph_id: "g".to_owned(),
            parent_session_id: None,
        };
        let good = serde_json::to_value(Position {
            version: 1,
            authority: state.id.clone(),
            selector: selector_digest(&selector).unwrap(),
            high_water: 10,
            after: 2,
        })
        .unwrap();
        let seal = |plain: &[u8], aad: &[u8]| {
            let cipher = ChaCha20Poly1305::new_from_slice(&state.cursor_key).unwrap();
            let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
            let mut wire = vec![1];
            wire.extend_from_slice(&nonce);
            wire.extend(cipher.encrypt(&nonce, Payload { msg: plain, aad }).unwrap());
            URL_SAFE_NO_PAD.encode(wire)
        };
        for (field, value) in [
            ("version", serde_json::json!(2)),
            ("after", serde_json::json!(-1)),
            ("after", serde_json::json!(11)),
            ("high_water", serde_json::json!(0)),
            ("extra", serde_json::json!(true)),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            assert_eq!(
                decode_cursor(
                    &state,
                    &selector,
                    &seal(&serde_json::to_vec(&bad).unwrap(), AAD)
                ),
                Err(INVALID)
            );
        }
        let missing = {
            let mut value = good.clone();
            value.as_object_mut().unwrap().remove("after");
            value
        };
        let duplicate = format!("{{\"after\":2,{}", &good.to_string()[1..]);
        for plaintext in [
            serde_json::to_vec(&missing).unwrap(),
            duplicate.into_bytes(),
            vec![b' '; 1025],
        ] {
            assert_eq!(
                decode_cursor(&state, &selector, &seal(&plaintext, AAD)),
                Err(INVALID)
            );
        }
        assert_eq!(
            decode_cursor(
                &state,
                &selector,
                &seal(&serde_json::to_vec(&good).unwrap(), b"wrong context")
            ),
            Err(INVALID)
        );
    }
}
