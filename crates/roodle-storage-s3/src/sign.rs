//! Ký AWS Signature Version 4 cho S3 (path-style và virtual-hosted).
//!
//! Tách riêng để test được với vector chuẩn của AWS mà không cần mạng.
//! Không bao giờ ghi secret key vào thông báo lỗi hay log.

use hmac::{Hmac, Mac};
use roodle_core::i18n::{tr, Lang};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Thông tin credential cần cho SigV4. `Debug` che secret.
#[derive(Clone)]
pub struct S3Credentials {
    /// Access key id.
    pub access_key: String,
    /// Secret access key (không in ra log).
    pub secret_key: String,
    /// Session token tùy chọn (STS).
    pub session_token: Option<String>,
}

impl std::fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key", &"***")
            .field("secret_key", &"***")
            .field("session_token", &self.session_token.as_ref().map(|_| "***"))
            .finish()
    }
}

/// Kết quả ký: các header cần gửi kèm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedHeaders {
    /// Giá trị header `Authorization`.
    pub authorization: String,
    /// Giá trị header `x-amz-date`.
    pub amz_date: String,
    /// Giá trị header `x-amz-content-sha256`.
    pub content_sha256: String,
}

/// Băm SHA-256 hex lowercase.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key)
        .expect(&tr(Lang::En, "storage_s3.hmac_accepts_any_key_length"));
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// Dữ liệu đầu vào để ký một request S3.
pub struct SignInput<'a> {
    /// Phương thức HTTP (GET/PUT/HEAD/DELETE...).
    pub method: &'a str,
    /// Đường dẫn chuẩn hóa (không gồm query), vd `/bucket/key`.
    pub canonical_uri: &'a str,
    /// Query chuẩn hóa (rỗng nếu không có).
    pub canonical_query: &'a str,
    /// Header cần ký; phải chứa ít nhất `host`.
    pub headers: &'a [(String, String)],
    /// SHA-256 hex của body (hoặc hash rỗng).
    pub payload_hash: &'a str,
    /// Region SigV4.
    pub region: &'a str,
    /// Thời điểm dạng `YYYYMMDDTHHMMSSZ`.
    pub amz_date: &'a str,
}

/// Ký một request S3.
///
/// `input.headers` phải chứa ít nhất `host`; hàm sẽ tự thêm
/// `x-amz-content-sha256`, `x-amz-date` (và `x-amz-security-token` nếu có
/// session token). Trả về các header cần bổ sung.
pub fn sign_request(input: &SignInput<'_>, credentials: &S3Credentials) -> SignedHeaders {
    let SignInput {
        method,
        canonical_uri,
        canonical_query,
        headers,
        payload_hash,
        region,
        amz_date,
    } = *input;
    let mut all: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    all.push(("x-amz-content-sha256".to_string(), payload_hash.to_string()));
    all.push(("x-amz-date".to_string(), amz_date.to_string()));
    if let Some(token) = &credentials.session_token {
        all.push(("x-amz-security-token".to_string(), token.clone()));
    }
    all.sort_by(|a, b| a.0.cmp(&b.0));

    let mut canonical_headers = String::new();
    let mut signed_headers = Vec::with_capacity(all.len());
    for (name, value) in &all {
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(value);
        canonical_headers.push('\n');
        signed_headers.push(name.clone());
    }
    let signed_headers = signed_headers.join(";");

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );

    let date = amz_date.get(..8).unwrap_or(amz_date);
    let scope = format!("{date}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_date = hmac_sha256(
        format!("AWS4{}", credentials.secret_key).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        credentials.access_key
    );

    SignedHeaders {
        authorization,
        amz_date: amz_date.to_string(),
        content_sha256: payload_hash.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vector chuẩn của AWS ("GET Object" trong tài liệu SigV4).
    #[test]
    fn matches_aws_reference_vector() {
        let creds = S3Credentials {
            access_key: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            session_token: None,
        };
        let empty_hash = sha256_hex(b"");
        assert_eq!(
            empty_hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let headers = vec![
            (
                "host".to_string(),
                "examplebucket.s3.amazonaws.com".to_string(),
            ),
            ("range".to_string(), "bytes=0-9".to_string()),
        ];
        let input = SignInput {
            method: "GET",
            canonical_uri: "/test.txt",
            canonical_query: "",
            headers: &headers,
            payload_hash: &empty_hash,
            region: "us-east-1",
            amz_date: "20130524T000000Z",
        };
        let signed = sign_request(&input, &creds);
        assert!(
            signed.authorization.ends_with(
                "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            ),
            "Authorization mismatch with vector: {}",
            signed.authorization
        );
        assert!(signed
            .authorization
            .contains("SignedHeaders=host;range;x-amz-content-sha256;x-amz-date"));
    }

    #[test]
    fn credentials_debug_redacts_secrets() {
        let creds = S3Credentials {
            access_key: "AKIA-REDACT-ME".to_string(),
            secret_key: "super-secret-value".to_string(),
            session_token: Some("token-secret-value".to_string()),
        };
        let text = format!("{creds:?}");
        assert!(!text.contains("AKIA-REDACT-ME"));
        assert!(!text.contains("super-secret-value"));
        assert!(!text.contains("token-secret-value"));
        assert!(text.contains("***"));
    }
}
