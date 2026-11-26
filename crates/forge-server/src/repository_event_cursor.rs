use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use uuid::Uuid;

const CURSOR_VERSION: u8 = 1;
const CURSOR_PAYLOAD_BYTES: usize = 17;
const MAX_CURSOR_TOKEN_BYTES: usize = 96;
const CURSOR_DOMAIN: &[u8] = b"forge-repository-event-cursor\0";

/// One durable position in a stable repository event replay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RepositoryEventCursor {
    after: u64,
    through: u64,
}

impl RepositoryEventCursor {
    /// Creates a cursor bounded by an inclusive stable checkpoint.
    ///
    /// # Errors
    ///
    /// Rejects positions after their stable checkpoint.
    pub(super) const fn new(after: u64, through: u64) -> Result<Self, RepositoryEventCursorError> {
        if after > through {
            return Err(RepositoryEventCursorError);
        }
        Ok(Self { after, through })
    }

    /// Returns the exclusive sequence from which replay continues.
    #[must_use]
    pub(super) const fn after(self) -> u64 {
        self.after
    }

    /// Returns the inclusive stable replay checkpoint.
    #[must_use]
    pub(super) const fn through(self) -> u64 {
        self.through
    }
}

/// An invalid or unauthenticated repository event cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("repository event cursor is invalid")]
pub(super) struct RepositoryEventCursorError;

/// Encodes one opaque repository-bound cursor.
///
/// # Errors
///
/// Returns an error if the cursor cannot be authenticated with the supplied key.
pub(super) fn encode_repository_event_cursor(
    cursor: RepositoryEventCursor,
    repository_id: Uuid,
    key: &[u8; 32],
) -> Result<String, RepositoryEventCursorError> {
    let mut payload = [0; CURSOR_PAYLOAD_BYTES];
    payload[0] = CURSOR_VERSION;
    payload[1..9].copy_from_slice(&cursor.after.to_be_bytes());
    payload[9..17].copy_from_slice(&cursor.through.to_be_bytes());
    let signature = cursor_signature(&payload, repository_id, key)?;
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(payload),
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

/// Decodes one opaque repository-bound cursor, or `None` for a fresh stream.
///
/// # Errors
///
/// Rejects malformed, altered, or differently bound cursor tokens.
pub(super) fn decode_repository_event_cursor(
    token: &str,
    repository_id: Uuid,
    key: &[u8; 32],
) -> Result<Option<RepositoryEventCursor>, RepositoryEventCursorError> {
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() > MAX_CURSOR_TOKEN_BYTES {
        return Err(RepositoryEventCursorError);
    }
    let (payload, signature) = token.split_once('.').ok_or(RepositoryEventCursorError)?;
    let payload = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| RepositoryEventCursorError)?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| RepositoryEventCursorError)?;
    let mut mac = cursor_mac(repository_id, key)?;
    mac.update(&payload);
    mac.verify_slice(&signature)
        .map_err(|_| RepositoryEventCursorError)?;
    let payload: [u8; CURSOR_PAYLOAD_BYTES] =
        payload.try_into().map_err(|_| RepositoryEventCursorError)?;
    if payload[0] != CURSOR_VERSION {
        return Err(RepositoryEventCursorError);
    }
    let after = u64::from_be_bytes(
        payload[1..9]
            .try_into()
            .map_err(|_| RepositoryEventCursorError)?,
    );
    let through = u64::from_be_bytes(
        payload[9..17]
            .try_into()
            .map_err(|_| RepositoryEventCursorError)?,
    );
    RepositoryEventCursor::new(after, through).map(Some)
}

fn cursor_signature(
    payload: &[u8],
    repository_id: Uuid,
    key: &[u8; 32],
) -> Result<[u8; 32], RepositoryEventCursorError> {
    let mut mac = cursor_mac(repository_id, key)?;
    mac.update(payload);
    Ok(mac.finalize().into_bytes().into())
}

fn cursor_mac(
    repository_id: Uuid,
    key: &[u8; 32],
) -> Result<Hmac<Sha256>, RepositoryEventCursorError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| RepositoryEventCursorError)?;
    mac.update(CURSOR_DOMAIN);
    mac.update(repository_id.as_bytes());
    Ok(mac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_is_opaque_authenticated_and_repository_bound()
    -> Result<(), Box<dyn std::error::Error>> {
        let repository_id = Uuid::from_u128(1);
        let other_repository_id = Uuid::from_u128(2);
        let key = [7; 32];
        let cursor = RepositoryEventCursor::new(4, 9)?;
        assert_eq!(cursor.after(), 4);
        assert_eq!(cursor.through(), 9);
        let token = encode_repository_event_cursor(cursor, repository_id, &key)?;

        assert!(!token.contains("4:9"));
        assert!(!token.contains(&repository_id.to_string()));
        assert_eq!(
            decode_repository_event_cursor(&token, repository_id, &key)?,
            Some(cursor)
        );
        assert!(decode_repository_event_cursor(&token, other_repository_id, &key).is_err());
        assert!(decode_repository_event_cursor(&token, repository_id, &[8; 32]).is_err());
        Ok(())
    }

    #[test]
    fn cursor_rejects_alteration_invalid_positions_and_hostile_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        let repository_id = Uuid::from_u128(1);
        let key = [7; 32];
        let token =
            encode_repository_event_cursor(RepositoryEventCursor::new(4, 9)?, repository_id, &key)?;
        let mut altered = token.into_bytes();
        let index = altered.len() / 2;
        altered[index] = if altered[index] == b'A' { b'B' } else { b'A' };
        let altered = String::from_utf8(altered)?;

        assert!(decode_repository_event_cursor(&altered, repository_id, &key).is_err());
        assert!(decode_repository_event_cursor(&"A".repeat(1_024), repository_id, &key).is_err());
        assert_eq!(
            decode_repository_event_cursor("", repository_id, &key)?,
            None
        );
        assert!(RepositoryEventCursor::new(10, 9).is_err());
        Ok(())
    }
}
