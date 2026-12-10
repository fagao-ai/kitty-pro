//! The interface files this process serves: embedded in a release binary, or a
//! directory while developing the page and the server together.

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use std::{path::PathBuf, sync::Arc};

/// One file from the NSH web package, keyed by its URL path.
#[derive(Clone, Copy)]
pub(crate) struct EmbeddedFile {
    pub(crate) path: &'static str,
    pub(crate) bytes: &'static [u8],
}

mod generated {
    use super::EmbeddedFile;
    include!(concat!(env!("OUT_DIR"), "/embedded_site.rs"));
}

#[derive(Clone)]
pub(crate) enum Site {
    Embedded(EmbeddedSite),
    Directory(Arc<PathBuf>),
}

impl Site {
    /// A runtime directory wins because it is how the page is developed without
    /// rebuilding the server. A release build has no directory to fall back to:
    /// the packaged files were compiled in, so the executable is the whole product.
    pub(crate) fn discover() -> Self {
        if let Some(directory) = std::env::var_os("KITTY_WEB_DIR") {
            return Self::Directory(Arc::new(PathBuf::from(directory)));
        }
        if !generated::FILES.is_empty() {
            return Self::Embedded(EmbeddedSite {
                files: generated::FILES,
            });
        }
        Self::Directory(Arc::new(public_directory()))
    }
}

/// Where a development build expects the packaged site when nothing was embedded.
fn public_directory() -> PathBuf {
    let executable = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    executable
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("public")
}

#[derive(Clone)]
pub(crate) struct EmbeddedSite {
    pub(crate) files: &'static [EmbeddedFile],
}

impl EmbeddedSite {
    fn file(&self, path: &str) -> Option<&'static EmbeddedFile> {
        self.files.iter().find(|file| file.path == path)
    }

    fn compressed(&self, path: &str, suffix: &str) -> Option<&'static EmbeddedFile> {
        self.file(&format!("{path}.{suffix}"))
    }
}

/// Serve the compiled-in page, with the same shell fallback and JSON 404s as the
/// directory-backed server.
pub(crate) async fn serve_embedded(
    State(site): State<EmbeddedSite>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, HeaderValue::from_static("GET, HEAD"))],
        )
            .into_response();
    }

    if crate::in_api_namespace(uri.path()) {
        return crate::resource_missing(uri.path());
    }

    let Some(url_path) = asset_path(&uri) else {
        return crate::resource_missing(uri.path());
    };
    let Some(original) = site.file(&url_path) else {
        return if crate::names_a_file(uri.path()) {
            crate::resource_missing(uri.path())
        } else {
            serve_shell(&site)
        };
    };

    let brotli = site.compressed(&url_path, "br");
    let gzip = site.compressed(&url_path, "gz");
    let has_compressed = brotli.is_some() || gzip.is_some();
    let (file, encoding) = match (
        brotli.filter(|_| accepts_encoding(&headers, "br")),
        gzip.filter(|_| accepts_encoding(&headers, "gzip")),
    ) {
        (Some(file), _) => (file, Some("br")),
        (None, Some(file)) => (file, Some("gzip")),
        (None, None) => (original, None),
    };

    let mut response = Body::from(file.bytes).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type(&url_path));
    if let Some(encoding) = encoding {
        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    }
    if has_compressed {
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    if method == Method::HEAD {
        *response.body_mut() = Body::empty();
    }
    response
}

fn serve_shell(site: &EmbeddedSite) -> Response {
    let Some(index) = site.file("index.html") else {
        return (
            StatusCode::NOT_FOUND,
            "未找到界面文件：这个二进制没有嵌入 web 站点",
        )
            .into_response();
    };
    let mut response = Body::from(index.bytes).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(TEXT_HTML));
    response
}

/// Resolve the request path to a file key, refusing `..` rather than letting a
/// URL escape the embedded table.
fn asset_path(uri: &Uri) -> Option<String> {
    let decoded = percent_decode_str(uri.path()).decode_utf8().ok()?;
    let relative = decoded.strip_prefix('/').unwrap_or(&decoded);
    if relative.is_empty() {
        return Some("index.html".into());
    }
    let mut parts = Vec::new();
    for part in relative.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            _ => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn accepts_encoding(headers: &HeaderMap, coding: &str) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| {
            let mut parts = item.trim().split(';');
            let name = parts.next().unwrap_or_default().trim();
            if !name.eq_ignore_ascii_case(coding) {
                return false;
            }
            !parts.any(|parameter| {
                parameter
                    .trim()
                    .strip_prefix("q=")
                    .and_then(|quality| quality.trim().parse::<f32>().ok())
                    .is_some_and(|quality| quality <= 0.0)
            })
        })
}

const TEXT_HTML: &str = "text/html; charset=utf-8";

fn content_type(path: &str) -> HeaderValue {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let value = if mime.as_ref() == "text/html" {
        TEXT_HTML
    } else {
        mime.as_ref()
    };
    HeaderValue::from_str(value)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(path: &str) -> Uri {
        path.parse().expect("a URI path")
    }

    #[test]
    fn a_root_request_is_the_shell_and_a_deep_link_has_no_file_key() {
        assert_eq!(asset_path(&uri("/")), Some("index.html".into()));
        assert_eq!(
            asset_path(&uri("/icons/32.hash.png")),
            Some("icons/32.hash.png".into())
        );
        assert_eq!(asset_path(&uri("/settings")), Some("settings".into()));
    }

    #[test]
    fn a_dot_dot_segment_is_refused_before_lookup() {
        assert_eq!(asset_path(&uri("/../profile.json")), None);
        assert_eq!(asset_path(&uri("/icons/%2e%2e/secret")), None);
    }

    #[test]
    fn compressed_variants_are_negotiated_with_q_zero_refused() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br;q=0, gzip"),
        );
        assert!(!accepts_encoding(&headers, "br"));
        assert!(accepts_encoding(&headers, "gzip"));
    }
}
