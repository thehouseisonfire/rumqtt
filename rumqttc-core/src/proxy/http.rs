use std::io;
use std::net::Ipv6Addr;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::ProxyCredentials;
use crate::DynAsyncReadWrite;

const MAX_RESPONSE_BYTES: usize = 4096;
const MAX_RESPONSE_HEADERS: usize = 16;
const URI_SUB_DELIMITERS: &str = "!$&'()*+,;=";

/// Failure while establishing an HTTP CONNECT tunnel.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HttpProxyError {
    #[error("invalid CONNECT target host")]
    InvalidTarget,
    #[error("HTTP proxy I/O: {0}")]
    Io(#[from] io::Error),
    #[error("proxy closed the stream before completing the CONNECT response")]
    UnexpectedEof,
    #[error("CONNECT response headers exceed {MAX_RESPONSE_BYTES} bytes")]
    ResponseHeadersTooLarge,
    #[error("malformed CONNECT response")]
    MalformedResponse,
    #[error("proxy rejected CONNECT with HTTP status {0}")]
    Status(u16),
}

pub(super) async fn connect(
    mut stream: DynAsyncReadWrite,
    host: &str,
    port: u16,
    credentials: Option<&ProxyCredentials>,
) -> Result<DynAsyncReadWrite, HttpProxyError> {
    let ipv6 = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    // Some proxies accept raw UTF-8 broker names in the CONNECT authority.
    let authority = if is_name(host, |character| {
        if character.is_ascii() {
            is_unreserved_or_sub_delimiter(character)
        } else {
            !character.is_whitespace() && !character.is_control()
        }
    }) {
        format!("{host}:{port}")
    } else if is_ipv6_literal(ipv6) {
        format!("[{ipv6}]:{port}")
    } else {
        return Err(HttpProxyError::InvalidTarget);
    };
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(credentials) = credentials {
        request.push_str("Proxy-Authorization: Basic ");
        STANDARD.encode_string(
            format!("{}:{}", credentials.username, credentials.password),
            &mut request,
        );
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let mut stream = BufReader::with_capacity(MAX_RESPONSE_BYTES, stream);
    read_response(&mut stream).await?;
    if stream.buffer().is_empty() {
        Ok(stream.into_inner())
    } else {
        // Preserve bytes that belong to the tunneled protocol.
        Ok(Box::new(stream))
    }
}

fn is_ipv6_literal(host: &str) -> bool {
    let Some((address, zone)) = host.split_once('%') else {
        return host.parse::<Ipv6Addr>().is_ok();
    };
    if address.parse::<Ipv6Addr>().is_err() {
        return false;
    }

    // Raw zones can contain URI sub-delimiters, for example in "%eth+0".
    // A bare "%25" can be the raw numeric scope 25.
    (!zone.is_empty() && zone.chars().all(is_unreserved_or_sub_delimiter))
        || zone
            .strip_prefix("25")
            .is_some_and(|zone| is_name(zone, is_unreserved))
}

const fn is_unreserved(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '.' | '_' | '~')
}

fn is_unreserved_or_sub_delimiter(character: char) -> bool {
    is_unreserved(character) || URI_SUB_DELIMITERS.contains(character)
}

fn is_name(name: &str, allow_character: impl Fn(char) -> bool) -> bool {
    if name.is_empty() {
        return false;
    }

    let mut characters = name.chars();
    while let Some(character) = characters.next() {
        match character {
            '%' => match (characters.next(), characters.next()) {
                (Some(high), Some(low)) if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => {}
                _ => return false,
            },
            _ if allow_character(character) => {}
            _ => return false,
        }
    }
    true
}

async fn read_response(stream: &mut BufReader<DynAsyncReadWrite>) -> Result<(), HttpProxyError> {
    // Limit the entire response sequence, including informational headers.
    let mut stream = stream.take(MAX_RESPONSE_BYTES as u64);
    let mut response = Vec::new();
    loop {
        response.clear();
        loop {
            let start = response.len();
            if stream.limit() == 0 {
                return Err(HttpProxyError::ResponseHeadersTooLarge);
            }
            if stream.read_until(b'\n', &mut response).await? == 0 {
                return Err(HttpProxyError::UnexpectedEof);
            }
            if matches!(&response[start..], b"\r\n" | b"\n") {
                if start != 0 {
                    break;
                }
                // Leading empty lines still count against the response size limit.
                response.clear();
            }
        }

        let mut headers = [httparse::EMPTY_HEADER; MAX_RESPONSE_HEADERS];
        let mut parsed = httparse::Response::new(&mut headers);
        let parsed_length = parsed
            .parse(&response)
            .map_err(|_| HttpProxyError::MalformedResponse)?;
        let (httparse::Status::Complete(_), Some(status)) = (parsed_length, parsed.code) else {
            return Err(HttpProxyError::MalformedResponse);
        };
        match status {
            200..=299 => return Ok(()),
            // CONNECT establishes a tunnel through a final 2xx response.
            100 | 102..=199 => {}
            _ => return Err(HttpProxyError::Status(status)),
        }
    }
}
