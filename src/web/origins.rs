use std::{fmt, str::FromStr, sync::Arc};

use axum::http::Uri;

/// The origin under which a reverse proxy serves the web interface, such as
/// `https://tuifolio.example.org`. Normalized to `scheme://host[:port]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicUrl(String);

#[derive(Debug, thiserror::Error)]
#[error("public URL must be http(s)://host[:port] without a path, query or user info: {0}")]
pub struct InvalidPublicUrl(String);

impl FromStr for PublicUrl {
    type Err = InvalidPublicUrl;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidPublicUrl(value.to_string());
        let uri: Uri = value.parse().map_err(|_| invalid())?;
        let scheme = uri
            .scheme_str()
            .filter(|scheme| matches!(*scheme, "http" | "https"));
        let authority = uri
            .authority()
            .filter(|authority| !authority.as_str().contains('@'));
        let path_is_root = matches!(uri.path(), "" | "/");
        match (scheme, authority) {
            (Some(scheme), Some(authority)) if path_is_root && uri.query().is_none() => Ok(Self(
                format!("{scheme}://{}", authority.as_str().to_ascii_lowercase()),
            )),
            _ => Err(invalid()),
        }
    }
}

impl fmt::Display for PublicUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Origins whose `Host` and `Origin` headers the web interface accepts: the
/// local addresses and, behind a reverse proxy, its public URL. Anything else
/// is rejected to guard against DNS rebinding and cross-site form posts.
#[derive(Clone, Debug)]
pub(super) struct AllowedOrigins(Arc<[String]>);

impl AllowedOrigins {
    pub fn new(port: u16, public_url: Option<&PublicUrl>) -> Self {
        let mut origins = vec![
            format!("http://127.0.0.1:{port}"),
            format!("http://localhost:{port}"),
        ];
        origins.extend(public_url.map(|url| url.0.clone()));
        Self(origins.into())
    }

    pub fn allows_host(&self, host: &str) -> bool {
        self.0
            .iter()
            .any(|origin| authority(origin).eq_ignore_ascii_case(host))
    }

    pub fn allows_origin(&self, origin: &str) -> bool {
        self.0
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(origin))
    }
}

fn authority(origin: &str) -> &str {
    origin
        .split_once("://")
        .map_or(origin, |(_, authority)| authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_urls_are_normalized_origins() {
        let url: PublicUrl = "https://Tuifolio.Example.org/".parse().unwrap();
        assert_eq!(url.to_string(), "https://tuifolio.example.org");
        let url: PublicUrl = "http://nas.lan:8443".parse().unwrap();
        assert_eq!(url.to_string(), "http://nas.lan:8443");
    }

    #[test]
    fn public_urls_reject_paths_queries_credentials_and_other_schemes() {
        for value in [
            "tuifolio.example.org",
            "ftp://tuifolio.example.org",
            "https://tuifolio.example.org/app",
            "https://tuifolio.example.org/?a=1",
            "https://user:secret@tuifolio.example.org",
            "",
        ] {
            assert!(value.parse::<PublicUrl>().is_err(), "{value}");
        }
    }

    #[test]
    fn local_origins_are_always_allowed_and_the_public_url_only_when_set() {
        let local = AllowedOrigins::new(3000, None);
        assert!(local.allows_host("127.0.0.1:3000"));
        assert!(local.allows_host("localhost:3000"));
        assert!(local.allows_origin("http://localhost:3000"));
        assert!(!local.allows_host("tuifolio.example.org"));

        let url: PublicUrl = "https://tuifolio.example.org".parse().unwrap();
        let proxied = AllowedOrigins::new(3000, Some(&url));
        assert!(proxied.allows_host("tuifolio.example.org"));
        assert!(proxied.allows_host("TUIFOLIO.example.org"));
        assert!(proxied.allows_origin("https://tuifolio.example.org"));
        assert!(!proxied.allows_origin("http://tuifolio.example.org"));
        assert!(!proxied.allows_host("tuifolio.example.org:3000"));
        assert!(proxied.allows_host("127.0.0.1:3000"));
    }
}
