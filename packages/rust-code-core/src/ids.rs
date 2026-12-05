use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static LAST_TIMESTAMP: AtomicU64 = AtomicU64::new(0);
static COUNTER: AtomicU64 = AtomicU64::new(0);

const CHARS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Mirrors packages/schema/src/identifier.ts: 12 hex chars of
/// (timestamp * 0x1000 + counter) followed by 14 random base62 chars.
fn create(descending: bool, timestamp: u64) -> String {
    let last = LAST_TIMESTAMP.load(Ordering::Relaxed);
    if timestamp != last {
        LAST_TIMESTAMP.store(timestamp, Ordering::Relaxed);
        COUNTER.store(0, Ordering::Relaxed);
    }
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    let current = (timestamp as u128) * 0x1000u128 + counter as u128;
    let value = if descending { !current } else { current };

    let mut out = String::with_capacity(26);
    for index in 0..6 {
        let byte = ((value >> (40 - 8 * index)) & 0xff) as u8;
        out.push_str(&format!("{byte:02x}"));
    }
    let mut bytes = [0u8; 14];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    for byte in bytes {
        out.push(CHARS[(byte % 62) as usize] as char);
    }
    out
}

pub fn ascending() -> String {
    create(false, now_millis())
}

pub fn descending() -> String {
    create(true, now_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_have_expected_shape() {
        let asc = ascending();
        assert_eq!(asc.len(), 26);
        assert!(asc.chars().take(12).all(|c| c.is_ascii_hexdigit()));

        let a = create(false, 1_000_000);
        let b = create(false, 1_000_000);
        // Same timestamp: counter makes the time prefix strictly ascending.
        assert!(b.chars().take(12).collect::<String>() > a.chars().take(12).collect::<String>());

        let d1 = create(true, 2_000_000);
        let d2 = create(true, 2_000_000);
        // Descending IDs sort newest-first as plain strings.
        assert!(d1.chars().take(12).collect::<String>() > d2.chars().take(12).collect::<String>());
    }
}
