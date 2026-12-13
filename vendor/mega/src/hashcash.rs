//! MEGA's proof-of-work check ("hashcash").
//!
//! The API may answer a `/cs` request with HTTP 402 and a header such as
//! `X-Hashcash: 1:180:1731410499:<64 base64 chars>`
//! (version, easiness, timestamp, token). The client must find a 32-bit
//! nonce so that SHA-256 of `nonce (big endian) || token repeated 262144 times`
//! starts with a 32-bit big-endian word at or below a threshold derived from
//! the easiness, then send the request again with
//! `X-Hashcash: 1:<token>:<base64url(nonce)>`.
//!
//! Ported from `src/hashcash.cpp` in the official MEGA C++ SDK (BSD-2-Clause).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

const TOKEN_BYTES: usize = 48;
const REPEAT: usize = 262_144; // 12 MB / 48 B

/// A challenge read from an `X-Hashcash` response header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Challenge {
    pub easiness: u8,
    pub token: String,
}

/// Parses `1:<easiness>:<timestamp>:<token>`. Anything else is ignored, as the SDK does.
pub fn parse_header(value: &str) -> Option<Challenge> {
    let mut parts = value.trim().splitn(4, ':');
    let version: u32 = parts.next()?.parse().ok()?;
    let easiness: u32 = parts.next()?.parse().ok()?;
    let _timestamp = parts.next()?;
    let token = parts.next()?;
    if version != 1 || easiness > 255 || token.len() != 64 {
        return None;
    }
    Some(Challenge {
        easiness: easiness as u8,
        token: token.to_string(),
    })
}

fn threshold(easiness: u8) -> u32 {
    let e = u32::from(easiness);
    (((e & 63) << 1) + 1) << ((e >> 6) * 7 + 3)
}

/// Finds the nonce on all cores and returns the full `X-Hashcash` header value
/// to send back. Blocking: run it on a blocking thread.
pub fn solve(challenge: &Challenge) -> Option<String> {
    let token = BASE64_URL_SAFE_NO_PAD.decode(&challenge.token).ok()?;
    if token.len() != TOKEN_BYTES {
        return None;
    }
    // The token repeated to 12 MB. The nonce goes in front of it, so only the
    // first block changes between attempts.
    let mut area = Vec::with_capacity(4 + TOKEN_BYTES * REPEAT);
    area.extend_from_slice(&[0u8; 4]);
    for _ in 0..REPEAT {
        area.extend_from_slice(&token);
    }
    let area = Arc::new(area);
    let limit = threshold(challenge.easiness);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1) as u32;
    let stop = Arc::new(AtomicBool::new(false));

    let handles: Vec<_> = (0..workers)
        .map(|start| {
            let area = Arc::clone(&area);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut block = [0u8; 64];
                block[4..].copy_from_slice(&area[4..64]);
                let rest = &area[64..];
                let mut n = start;
                while !stop.load(Ordering::Relaxed) {
                    block[..4].copy_from_slice(&n.to_be_bytes());
                    let mut hasher = Sha256::new();
                    hasher.update(block);
                    hasher.update(rest);
                    let digest = hasher.finalize();
                    let word = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
                    if word <= limit {
                        stop.store(true, Ordering::Relaxed);
                        return Some(n);
                    }
                    n = n.checked_add(workers)?;
                }
                None
            })
        })
        .collect();

    let nonce = handles
        .into_iter()
        .filter_map(|handle| handle.join().ok().flatten())
        .next()?;
    let nonce = BASE64_URL_SAFE_NO_PAD.encode(nonce.to_be_bytes());
    Some(format!("1:{}:{}", challenge.token, nonce))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_sdk_example_header() {
        let header = "1:100:1731410499:RUvIePV2PNO8ofg8xp1aT5ugBcKSEzwKoLBw9o4E6F_fmn44eC3oMpv388UtFl2K";
        let challenge = parse_header(header).unwrap();
        assert_eq!(challenge.easiness, 100);
        assert_eq!(challenge.token.len(), 64);
        assert!(parse_header("2:100:1:x").is_none());
        assert!(parse_header("1:300:1:RUvIePV2PNO8ofg8xp1aT5ugBcKSEzwKoLBw9o4E6F_fmn44eC3oMpv388UtFl2K").is_none());
    }

    #[test]
    fn thresholds_match_the_sdk_formula() {
        assert_eq!(threshold(0), 1 << 3);
        assert_eq!(threshold(63), 127 << 3);
        assert_eq!(threshold(64), 1 << 10);
        assert_eq!(threshold(180), 105 << 17);
    }

    #[test]
    fn solves_and_the_answer_verifies() {
        // Easiness 255 is the easiest the format allows, so the test stays quick.
        let header = "1:255:1731410499:RUvIePV2PNO8ofg8xp1aT5ugBcKSEzwKoLBw9o4E6F_fmn44eC3oMpv388UtFl2K";
        let challenge = parse_header(header).unwrap();
        let answer = solve(&challenge).unwrap();
        let nonce_b64 = answer.rsplit(':').next().unwrap();
        let nonce = BASE64_URL_SAFE_NO_PAD.decode(nonce_b64).unwrap();
        let token = BASE64_URL_SAFE_NO_PAD.decode(&challenge.token).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(&nonce);
        for _ in 0..REPEAT {
            hasher.update(&token);
        }
        let digest = hasher.finalize();
        let word = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        assert!(word <= threshold(challenge.easiness));
    }
}
