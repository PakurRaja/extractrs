use std::time::Duration;

use reqwest::{
    Client, Url,
    header::{CONTENT_DISPOSITION, CONTENT_TYPE},
};

use crate::error::ExtractError;

const MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;
const MAX_DOCUMENT_BYTES: usize = 100 * 1024 * 1024;

#[derive(Clone)]
pub struct Fetcher {
    client: Client,
}

impl Fetcher {
    pub fn new(user_agent: &str, timeout: Duration) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .user_agent(user_agent)
            .timeout(timeout)
            .build()?;
        Ok(Self { client })
    }

    pub async fn fetch_bytes(&self, input: &str) -> Result<FetchedResponse, ExtractError> {
        let url = Url::parse(input).map_err(|_| ExtractError::InvalidUrl(input.to_owned()))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(ExtractError::InvalidUrl(input.to_owned()));
        }

        let path = url.path().to_ascii_lowercase();
        let mut response = self.client.get(url).send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(ExtractError::HttpStatus {
                status,
                reason: status
                    .canonical_reason()
                    .unwrap_or("unknown status")
                    .to_owned(),
            });
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let content_disposition = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok());
        let response_limit = response_limit(&path, content_type.as_deref(), content_disposition);
        if response
            .content_length()
            .is_some_and(|length| length > response_limit as u64)
        {
            return Err(ExtractError::ResponseTooLarge {
                limit: response_limit,
            });
        }

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len().saturating_add(chunk.len()) > response_limit {
                return Err(ExtractError::ResponseTooLarge {
                    limit: response_limit,
                });
            }
            body.extend_from_slice(&chunk);
        }

        Ok(FetchedResponse {
            bytes: body,
            content_type,
        })
    }
}

fn response_limit(path: &str, content_type: Option<&str>, disposition: Option<&str>) -> usize {
    let mime = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let filename = disposition.unwrap_or_default().to_ascii_lowercase();
    let is_document = mime == "application/pdf"
        || mime.starts_with("image/")
        || mime == "application/msword"
        || mime == "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        || [
            ".pdf", ".doc", ".docx", ".png", ".jpg", ".jpeg", ".tif", ".tiff", ".webp", ".bmp",
        ]
        .iter()
        .any(|extension| path.ends_with(extension) || filename.contains(extension));
    if is_document {
        MAX_DOCUMENT_BYTES
    } else {
        MAX_RESPONSE_BYTES
    }
}

#[derive(Debug, Clone)]
pub struct FetchedResponse {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

pub fn decode_html(bytes: &[u8], content_type: Option<&str>) -> String {
    if let Some(label) = content_type.and_then(charset_from_content_type) {
        if let Some(encoding) = encoding_rs::Encoding::for_label(label.as_bytes()) {
            return encoding.decode_with_bom_removal(bytes).0.into_owned();
        }
    }

    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
    if let Some(label) = charset_from_html(&head) {
        if let Some(encoding) = encoding_rs::Encoding::for_label(label.as_bytes()) {
            return encoding.decode_with_bom_removal(bytes).0.into_owned();
        }
    }

    String::from_utf8_lossy(bytes).into_owned()
}

fn charset_from_content_type(value: &str) -> Option<&str> {
    value.split(';').skip(1).find_map(|parameter| {
        let (key, value) = parameter.trim().split_once('=')?;
        (key.trim().eq_ignore_ascii_case("charset")).then(|| value.trim().trim_matches(['\'', '"']))
    })
}

fn charset_from_html(head: &str) -> Option<&str> {
    let index = head.find("charset")?;
    let remainder = head[index + "charset".len()..]
        .trim_start()
        .strip_prefix('=')?
        .trim_start();
    let remainder = remainder.trim_start_matches(['\'', '"']);
    let end = remainder
        .find(|character: char| {
            !character.is_ascii_alphanumeric() && !matches!(character, '-' | '_' | '.')
        })
        .unwrap_or(remainder.len());
    (end > 0).then_some(&remainder[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_charset_in_content_type() {
        assert_eq!(
            charset_from_content_type("text/html; charset=windows-1252"),
            Some("windows-1252")
        );
    }

    #[test]
    fn decodes_a_declared_legacy_charset() {
        let bytes = [0x63, 0x61, 0x66, 0xe9];
        assert_eq!(
            decode_html(&bytes, Some("text/html; charset=windows-1252")),
            "café"
        );
    }

    #[test]
    fn allows_larger_responses_for_document_urls_and_mime_types() {
        assert_eq!(
            response_limit("/lic/viewpdf.php", Some("application/pdf"), None),
            MAX_DOCUMENT_BYTES
        );
        assert_eq!(
            response_limit(
                "/download",
                Some("application/octet-stream"),
                Some("attachment; filename=\"case.docx\"")
            ),
            MAX_DOCUMENT_BYTES
        );
        assert_eq!(
            response_limit("/article", Some("text/html"), None),
            MAX_RESPONSE_BYTES
        );
    }
}
