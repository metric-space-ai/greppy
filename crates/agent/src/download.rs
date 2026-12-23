//! Fetch a file over HTTPS, without a program such as curl.

use std::time::Duration;

/// Hand the body of `url` to `take`, piece by piece. Redirects are followed,
/// but never to an unencrypted address; plain HTTP works on this machine only.
pub fn download(
    url: &str,
    take: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<(), String> {
    let address = reqwest::Url::parse(url).map_err(|error| format!("{url}: {error}"))?;
    let local = matches!(
        address.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]")
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .https_only(!local)
            .user_agent(concat!("greppy/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| error.to_string())?;
        let failed = |error: reqwest::Error| {
            let mut text = error.to_string();
            let mut cause = std::error::Error::source(&error);
            while let Some(next) = cause {
                text.push_str(&format!(": {next}"));
                cause = next.source();
            }
            text
        };
        let mut response = client.get(address).send().await.map_err(failed)?;
        if !response.status().is_success() {
            return Err(format!("{url}: HTTP {}", response.status()));
        }
        while let Some(piece) = response.chunk().await.map_err(failed)? {
            take(&piece).map_err(|error| error.to_string())?;
        }
        Ok(())
    })
}

/// A small text, such as a list of checksums.
pub fn download_text(url: &str) -> Result<String, String> {
    const LIMIT: usize = 8 << 20;
    let mut text = Vec::new();
    download(url, &mut |piece| {
        if text.len() + piece.len() > LIMIT {
            return Err(std::io::Error::other("the answer is too large"));
        }
        text.extend_from_slice(piece);
        Ok(())
    })?;
    String::from_utf8(text).map_err(|_| format!("{url}: not a text"))
}
