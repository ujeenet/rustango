//! JSON from a request, with its size checked before it is parsed.

use serde::de::DeserializeOwned;

/// The most JSON one request or field may hold, whatever limits an app sets.
#[cfg(feature = "forms")]
pub(crate) const MAX_JSON_BYTES: usize = 64 * 1024 * 1024;

/// Why [`parse_max`] refused the text.
#[derive(Debug, thiserror::Error)]
pub(crate) enum JsonInputError {
    #[error("JSON is larger than {max} bytes")]
    TooLarge { max: usize },
    #[error(transparent)]
    Invalid(#[from] serde_json::Error),
}

/// Parse `input` when it holds at most `max` bytes.
pub(crate) fn parse_max<T: DeserializeOwned>(
    input: impl AsRef<[u8]>,
    max: usize,
) -> Result<T, JsonInputError> {
    let input = input.as_ref();
    if input.len() > max {
        return Err(JsonInputError::TooLarge { max });
    }
    Ok(serde_json::from_slice(input)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_is_checked_before_the_text() {
        assert_eq!(parse_max::<Vec<i32>>("[1,2]", 5).unwrap(), [1, 2]);
        let too_large = parse_max::<Vec<i32>>("[1,2]", 4).unwrap_err();
        assert!(matches!(too_large, JsonInputError::TooLarge { max: 4 }));
        let invalid = parse_max::<Vec<i32>>("[1,", 5).unwrap_err();
        assert!(matches!(invalid, JsonInputError::Invalid(_)));
    }
}
