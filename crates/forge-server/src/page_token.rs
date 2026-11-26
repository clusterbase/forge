use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use tonic::Status;

const INVALID_PAGE_TOKEN: &str = "page_token is invalid";
const ENCODED_SEQUENCE_LENGTH: usize = 11;

pub(crate) fn encode_sequence(sequence: u64) -> String {
    URL_SAFE_NO_PAD.encode(sequence.to_be_bytes())
}

pub(crate) fn decode_sequence(token: &str) -> Result<Option<u64>, Status> {
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() != ENCODED_SEQUENCE_LENGTH {
        return Err(Status::invalid_argument(INVALID_PAGE_TOKEN));
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| Status::invalid_argument(INVALID_PAGE_TOKEN))?;
    let bytes: [u8; 8] = decoded
        .try_into()
        .map_err(|_| Status::invalid_argument(INVALID_PAGE_TOKEN))?;
    let sequence = u64::from_be_bytes(bytes);
    if sequence == 0 {
        return Err(Status::invalid_argument(INVALID_PAGE_TOKEN));
    }
    Ok(Some(sequence))
}

#[cfg(test)]
mod tests {
    use super::{ENCODED_SEQUENCE_LENGTH, decode_sequence, encode_sequence};

    #[test]
    fn sequence_cursor_round_trips_and_rejects_malformed_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let encoded = encode_sequence(42);
        assert_eq!(encoded.len(), ENCODED_SEQUENCE_LENGTH);
        assert_eq!(decode_sequence(&encoded)?, Some(42));
        assert_eq!(decode_sequence("")?, None);
        assert!(decode_sequence("not-base64").is_err());
        assert!(decode_sequence("AA").is_err());
        assert!(decode_sequence(&encode_sequence(0)).is_err());
        Ok(())
    }
}
