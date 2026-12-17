//! Postcard-encoded argument payloads for the buffer-passing imports.

use crate::guest::invocation::{MAX_GUEST_HEADERS, MAX_GUEST_HEADER_BYTES};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchRequest<B = Vec<u8>> {
    pub method: String,
    pub url: String,
    #[serde(deserialize_with = "decode_headers")]
    pub headers: Vec<(String, String)>,
    #[serde(
        with = "serde_bytes",
        bound(
            serialize = "B: serde_bytes::Serialize",
            deserialize = "B: serde_bytes::Deserialize<'de>"
        )
    )]
    pub body: B,
}

fn decode_headers<'de, D>(deserializer: D) -> Result<Vec<(String, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error, SeqAccess, Visitor};
    struct Headers;
    impl<'de> Visitor<'de> for Headers {
        type Value = Vec<(String, String)>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bounded HTTP header pairs")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            if seq
                .size_hint()
                .is_some_and(|count| count > MAX_GUEST_HEADERS)
            {
                return Err(Error::custom("fetch header count exceeds limit"));
            }
            let mut headers = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            let mut remaining = MAX_GUEST_HEADER_BYTES;
            while let Some((name, value)) = seq.next_element::<(&str, &str)>()? {
                if headers.len() == MAX_GUEST_HEADERS {
                    return Err(Error::custom("fetch header count exceeds limit"));
                }
                remaining = remaining
                    .checked_sub(name.len())
                    .and_then(|n| n.checked_sub(value.len()))
                    .ok_or_else(|| Error::custom("fetch header bytes exceed limit"))?;
                headers.push((name.to_owned(), value.to_owned()));
            }
            Ok(headers)
        }
    }
    deserializer.deserialize_seq(Headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_decoding_rejects_excess_headers_including_empty_pairs() {
        let mut request = FetchRequest {
            method: String::new(),
            url: String::new(),
            headers: vec![(String::new(), String::new()); MAX_GUEST_HEADERS],
            body: Vec::<u8>::new(),
        };
        let decode = |request: &FetchRequest| {
            postcard::from_bytes::<FetchRequest>(&postcard::to_allocvec(request).unwrap())
        };
        assert_eq!(decode(&request).unwrap(), request);
        request.headers.push((String::new(), String::new()));
        assert!(decode(&request).is_err());
        request.headers = vec![(String::new(), "a".repeat(MAX_GUEST_HEADER_BYTES))];
        assert_eq!(decode(&request).unwrap(), request);
        request.headers[0].0.push('x');
        assert!(decode(&request).is_err());
    }
}
