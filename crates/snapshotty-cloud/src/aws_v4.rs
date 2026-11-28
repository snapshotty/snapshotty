use crate::types::{
    CloudError, parse_http_url, percent_decode, percent_encode_path, percent_encode_unreserved,
    to_lower_hex,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Signed HTTP request components produced by [`AwsV4Signer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// AWS Signature Version 4 request signer (used by AWS S3 and Cloudflare R2).
pub struct AwsV4Signer;

impl AwsV4Signer {
    pub const UNSIGNED_PAYLOAD: &'static str = "UNSIGNED-PAYLOAD";

    /// Sign an HTTP request using the current UTC timestamp.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_request(
        method: &str,
        url: &str,
        headers: &[(String, String)],
        payload_hash: &str,
        access_key: &str,
        secret_key: &str,
        region: &str,
        service: &str,
    ) -> Result<SignedRequest, CloudError> {
        Self::sign_request_at(
            method,
            url,
            headers,
            payload_hash,
            access_key,
            secret_key,
            region,
            service,
            Utc::now(),
        )
    }

    /// Sign an HTTP request with an explicit UTC timestamp (useful for deterministic SigV4 test vectors).
    #[allow(clippy::too_many_arguments)]
    pub fn sign_request_at(
        method: &str,
        url: &str,
        headers: &[(String, String)],
        payload_hash: &str,
        access_key: &str,
        secret_key: &str,
        region: &str,
        service: &str,
        now: DateTime<Utc>,
    ) -> Result<SignedRequest, CloudError> {
        let parsed = parse_http_url(url)
            .ok_or_else(|| CloudError::SigningFailed("Invalid request URL".to_string()))?;
        let method_upper = method.trim().to_ascii_uppercase();
        if method_upper.is_empty() {
            return Err(CloudError::SigningFailed("Invalid HTTP method".to_string()));
        }

        let host_header = parsed.host_header();
        let amz_date = Self::amz_date_string(now);
        let date_stamp = Self::date_stamp_string(now);
        let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");

        let mut all_headers: Vec<(String, String)> = headers
            .iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("host")
                    && !k.eq_ignore_ascii_case("x-amz-date")
                    && !k.eq_ignore_ascii_case("x-amz-content-sha256")
                    && !k.eq_ignore_ascii_case("authorization")
            })
            .cloned()
            .collect();

        all_headers.push(("Host".to_string(), host_header));
        all_headers.push(("x-amz-date".to_string(), amz_date.clone()));
        all_headers.push(("x-amz-content-sha256".to_string(), payload_hash.to_string()));

        let canonical_uri = Self::canonical_uri(&parsed.path);
        let canonical_query = Self::canonical_query(parsed.query.as_deref().unwrap_or(""));
        let (signed_headers, canonical_headers) = Self::canonical_headers(&all_headers);

        let canonical_request = format!(
            "{method_upper}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );

        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
            Self::sha256_hex(canonical_request.as_bytes())
        );

        let signing_key = Self::derive_signing_key(secret_key, &date_stamp, region, service);
        let signature = Self::hmac_sha256_hex(&signing_key, string_to_sign.as_bytes());
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
        );

        all_headers.push(("Authorization".to_string(), authorization));

        Ok(SignedRequest {
            method: method_upper,
            url: url.to_string(),
            headers: all_headers,
        })
    }

    /// Generate a presigned GET URL using the current UTC timestamp.
    pub fn presign_url(
        url: &str,
        access_key: &str,
        secret_key: &str,
        region: &str,
        service: &str,
        expire_seconds: u64,
    ) -> Result<String, CloudError> {
        Self::presign_url_at(
            url,
            access_key,
            secret_key,
            region,
            service,
            expire_seconds,
            Utc::now(),
        )
    }

    /// Generate a presigned GET URL with an explicit UTC timestamp.
    pub fn presign_url_at(
        url: &str,
        access_key: &str,
        secret_key: &str,
        region: &str,
        service: &str,
        expire_seconds: u64,
        now: DateTime<Utc>,
    ) -> Result<String, CloudError> {
        let parsed = parse_http_url(url)
            .ok_or_else(|| CloudError::SigningFailed("Invalid URL for presigning".to_string()))?;
        let host_header = parsed.host_header();
        let amz_date = Self::amz_date_string(now);
        let date_stamp = Self::date_stamp_string(now);
        let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
        let credential = format!("{access_key}/{credential_scope}");

        let canonical_uri = Self::canonical_uri(&parsed.path);

        let mut query_items: Vec<(String, String)> = vec![
            (
                "X-Amz-Algorithm".to_string(),
                "AWS4-HMAC-SHA256".to_string(),
            ),
            ("X-Amz-Credential".to_string(), credential),
            ("X-Amz-Date".to_string(), amz_date.clone()),
            ("X-Amz-Expires".to_string(), expire_seconds.to_string()),
            ("X-Amz-SignedHeaders".to_string(), "host".to_string()),
        ];
        query_items.sort_by(|a, b| a.0.cmp(&b.0));

        let canonical_query = query_items
            .iter()
            .map(|(k, v)| format!("{}={}", Self::uri_encode(k), Self::uri_encode(v)))
            .collect::<Vec<_>>()
            .join("&");

        let canonical_headers = format!("host:{host_header}\n");
        let signed_headers = "host";

        let canonical_request = format!(
            "GET\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\nUNSIGNED-PAYLOAD"
        );

        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
            Self::sha256_hex(canonical_request.as_bytes())
        );

        let signing_key = Self::derive_signing_key(secret_key, &date_stamp, region, service);
        let signature = Self::hmac_sha256_hex(&signing_key, string_to_sign.as_bytes());

        Ok(format!(
            "{}://{host_header}{canonical_uri}?{canonical_query}&X-Amz-Signature={signature}",
            parsed.scheme
        ))
    }

    pub fn canonical_uri(path: &str) -> String {
        let decoded = percent_decode(path);
        percent_encode_path(&decoded)
    }

    pub fn canonical_query(query: &str) -> String {
        if query.is_empty() {
            return String::new();
        }
        let mut pairs: Vec<String> = query
            .split('&')
            .filter(|part| !part.is_empty())
            .map(|part| {
                let (raw_k, raw_v) = match part.split_once('=') {
                    Some((k, v)) => (k, v),
                    None => (part, ""),
                };
                let k = Self::uri_encode(&percent_decode(raw_k));
                let v = Self::uri_encode(&percent_decode(raw_v));
                format!("{k}={v}")
            })
            .collect();
        pairs.sort();
        pairs.join("&")
    }

    pub fn canonical_headers(headers: &[(String, String)]) -> (String, String) {
        let mut normalized: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| {
                let key = k.trim().to_ascii_lowercase();
                let val = collapse_whitespace(v.trim());
                (key, val)
            })
            .collect();
        normalized.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        // Merge duplicate header names with commas per SigV4 specification.
        let mut merged: Vec<(String, String)> = Vec::with_capacity(normalized.len());
        for (k, v) in normalized {
            if let Some(last) = merged.last_mut()
                && last.0 == k
            {
                last.1.push(',');
                last.1.push_str(&v);
                continue;
            }
            merged.push((k, v));
        }

        let signed_headers = merged
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let canonical = merged
            .iter()
            .map(|(k, v)| format!("{k}:{v}\n"))
            .collect::<String>();

        (signed_headers, canonical)
    }

    pub fn derive_signing_key(
        secret_key: &str,
        date_stamp: &str,
        region: &str,
        service: &str,
    ) -> [u8; 32] {
        let k_secret = format!("AWS4{secret_key}");
        let k_date = Self::hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
        let k_region = Self::hmac_sha256(&k_date, region.as_bytes());
        let k_service = Self::hmac_sha256(&k_region, service.as_bytes());
        Self::hmac_sha256(&k_service, b"aws4_request")
    }

    pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
        let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
        mac.update(data);
        let bytes = mac.finalize().into_bytes();
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        out
    }

    pub fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
        to_lower_hex(&Self::hmac_sha256(key, data))
    }

    pub fn sha256_hex(data: &[u8]) -> String {
        let digest = Sha256::digest(data);
        to_lower_hex(&digest)
    }

    pub fn uri_encode(input: &str) -> String {
        percent_encode_unreserved(input)
    }

    pub fn amz_date_string(dt: DateTime<Utc>) -> String {
        dt.format("%Y%m%dT%H%M%SZ").to_string()
    }

    pub fn date_stamp_string(dt: DateTime<Utc>) -> String {
        dt.format("%Y%m%d").to_string()
    }

    /// Compute Base64-encoded MD5 digest (required by S3 for lifecycle configuration PUT).
    pub fn md5_base64(data: &[u8]) -> String {
        BASE64_STANDARD.encode(md5_digest(data))
    }
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

/// Pure RFC 1321 MD5 digest for S3 `Content-MD5` header.
pub(crate) fn md5_digest(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in padded.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;

        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// Builds and parses S3/R2 `LifecycleConfiguration` XML for rule ID `snapshotty-auto-expire` on `snapshotty/`.
pub struct LifecycleXmlParser;

impl LifecycleXmlParser {
    pub const RULE_ID: &'static str = "snapshotty-auto-expire";
    pub const OBJECT_PREFIX: &'static str = "snapshotty/";

    /// Parse lifecycle XML and extract individual `<Rule>...</Rule>` blocks.
    pub fn parse_rules(xml: &str) -> Vec<String> {
        let mut rules = Vec::new();
        let mut cursor = 0;
        while let Some(rel_start) = xml[cursor..].find("<Rule>") {
            let start = cursor + rel_start;
            let after_open = start + "<Rule>".len();
            let Some(rel_end) = xml[after_open..].find("</Rule>") else {
                break;
            };
            let end = after_open + rel_end + "</Rule>".len();
            rules.push(xml[start..end].to_string());
            cursor = end;
        }
        rules
    }

    /// Build a compact `<Rule>` XML block for `snapshotty-auto-expire` on `snapshotty/`.
    pub fn build_rule(days: u32) -> String {
        format!(
            "<Rule><ID>{}</ID><Filter><Prefix>{}</Prefix></Filter><Status>Enabled</Status><Expiration><Days>{days}</Days></Expiration></Rule>",
            Self::RULE_ID,
            Self::OBJECT_PREFIX
        )
    }

    /// Wrap `<Rule>` blocks in `<LifecycleConfiguration>...</LifecycleConfiguration>`.
    pub fn build_configuration(rules: &[String]) -> String {
        format!(
            "<LifecycleConfiguration>{}</LifecycleConfiguration>",
            rules.concat()
        )
    }

    /// Remove any rule belonging to `snapshotty-auto-expire`.
    pub fn remove_snapshotty_rule(rules: Vec<String>) -> Vec<String> {
        let marker = format!("<ID>{}</ID>", Self::RULE_ID);
        rules
            .into_iter()
            .filter(|rule| !rule.contains(&marker))
            .collect()
    }

    /// Extract the expiration `<Days>` value for rule ID `snapshotty-auto-expire`, if present.
    pub fn parse_expire_days(xml: &str) -> Option<u32> {
        for rule in Self::parse_rules(xml) {
            let id = extract_xml_tag_text(&rule, "ID")?;
            if id.trim() == Self::RULE_ID
                && let Some(days_str) = extract_xml_tag_text(&rule, "Days")
                && let Ok(days) = days_str.trim().parse::<u32>()
            {
                return Some(days);
            }
        }
        None
    }
}

pub(crate) fn extract_xml_tag_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rel_end = xml[start..].find(&close)?;
    Some(&xml[start..start + rel_end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn test_aws_sigv4_canonical_get_vector() {
        // Canonical AWS Signature Version 4 test vector (GET with query string)
        let dt = Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap();
        let signed = AwsV4Signer::sign_request_at(
            "GET",
            "https://examplebucket.s3.amazonaws.com?lifecycle",
            &[],
            &AwsV4Signer::sha256_hex(b""),
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            "s3",
            dt,
        )
        .unwrap();

        let auth = signed
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.as_str())
            .unwrap();

        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
        assert_eq!(
            AwsV4Signer::sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // Official AWS S3 SigV4 vector for GET /?lifecycle
        assert_eq!(
            auth.split("Signature=").nth(1).unwrap(),
            "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
        );
    }

    #[test]
    fn test_aws_sigv4_derive_signing_key_vector() {
        // Official AWS SigV4 GetObject key derivation test vector
        let key = AwsV4Signer::derive_signing_key(
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "20130524",
            "us-east-1",
            "s3",
        );
        assert_eq!(
            to_lower_hex(&key),
            "dbb893acc010964918f1fd433add87c70e8b0db6be30c1fbeafefa5ec6ba8378"
        );
    }

    #[test]
    fn test_aws_sigv4_presign_url_vector() {
        let dt = Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap();
        let presigned = AwsV4Signer::presign_url_at(
            "https://examplebucket.s3.amazonaws.com/test.txt",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            "s3",
            86400,
            dt,
        )
        .unwrap();

        assert!(presigned.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
        assert!(presigned.contains(
            "X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request"
        ));
        assert!(presigned.contains("X-Amz-Date=20130524T000000Z"));
        assert!(presigned.contains("X-Amz-Expires=86400"));
        assert!(presigned.contains("X-Amz-SignedHeaders=host"));
        assert!(presigned.ends_with(
            "X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        ));
    }

    #[test]
    fn test_canonical_query_and_headers() {
        assert_eq!(
            AwsV4Signer::canonical_query("prefix=snapshotty%2F&list-type=2&max-keys=1000"),
            "list-type=2&max-keys=1000&prefix=snapshotty%2F"
        );
        assert_eq!(AwsV4Signer::canonical_query("uploads"), "uploads=");
        let (signed, canonical) = AwsV4Signer::canonical_headers(&[
            ("X-Amz-Date".to_string(), "  20260101T000000Z ".to_string()),
            ("Host".to_string(), "s3.us-east-1.amazonaws.com".to_string()),
            (
                "Content-Type".to_string(),
                "text/plain;   charset=utf-8".to_string(),
            ),
        ]);
        assert_eq!(signed, "content-type;host;x-amz-date");
        assert_eq!(
            canonical,
            "content-type:text/plain; charset=utf-8\nhost:s3.us-east-1.amazonaws.com\nx-amz-date:20260101T000000Z\n"
        );
    }

    #[test]
    fn test_md5_rfc1321() {
        assert_eq!(
            to_lower_hex(&md5_digest(b"")),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            to_lower_hex(&md5_digest(b"abc")),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            to_lower_hex(&md5_digest(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn test_lifecycle_xml_build_and_parse() {
        let existing = "<Rule><ID>other-rule</ID><Filter><Prefix>logs/</Prefix></Filter><Status>Enabled</Status><Expiration><Days>30</Days></Expiration></Rule>";
        let snapshotty_rule = LifecycleXmlParser::build_rule(14);
        let config_xml = LifecycleXmlParser::build_configuration(&[
            existing.to_string(),
            snapshotty_rule.clone(),
        ]);

        let parsed = LifecycleXmlParser::parse_rules(&config_xml);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], existing);
        assert_eq!(parsed[1], snapshotty_rule);
        assert_eq!(LifecycleXmlParser::parse_expire_days(&config_xml), Some(14));

        let remaining = LifecycleXmlParser::remove_snapshotty_rule(parsed);
        assert_eq!(remaining, vec![existing.to_string()]);
        let after_remove = LifecycleXmlParser::build_configuration(&remaining);
        assert_eq!(LifecycleXmlParser::parse_expire_days(&after_remove), None);
    }
}
