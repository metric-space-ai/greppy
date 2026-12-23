//! What an address typed by a caller means on the page it is on.

use url::Url;

/// The absolute address, the way a browser's address bar and a link on the
/// current page would read it. Anything else is returned as it came, so the
/// network policy answers it.
pub(crate) fn absolute(typed: &str, current: impl FnOnce() -> String) -> String {
    let typed = typed.trim();
    if typed.starts_with(['/', '?', '#', '.']) {
        return Url::parse(&current())
            .ok()
            .filter(|page| matches!(page.scheme(), "http" | "https"))
            .and_then(|page| page.join(typed).ok())
            .map_or_else(|| typed.to_owned(), String::from);
    }
    let host_and_port = typed.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, port) = match host_and_port.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host_and_port, None),
    };
    let is_name = !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_alphanumeric() || c == '-')
        });
    let is_port = port.is_none_or(|port| port.parse::<u16>().is_ok());
    let local = host == "localhost" || host.starts_with("127.");
    if !is_name || !is_port || !(local || host.contains('.')) {
        return typed.to_owned();
    }
    format!("{}://{typed}", if local { "http" } else { "https" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_mean_what_a_browser_makes_of_them() {
        let page = "https://a.test/wiki/Festo?x=1#top";
        for (typed, meant) in [
            ("https://b.test/x", "https://b.test/x"),
            ("/wiki/Turck", "https://a.test/wiki/Turck"),
            (
                "?action=history",
                "https://a.test/wiki/Festo?action=history",
            ),
            ("#history", "https://a.test/wiki/Festo?x=1#history"),
            ("../about", "https://a.test/about"),
            ("//b.test/x", "https://b.test/x"),
            ("b.test", "https://b.test"),
            ("b.test:8443/x?y=1", "https://b.test:8443/x?y=1"),
            ("localhost:3000/x", "http://localhost:3000/x"),
            ("127.0.0.1:80", "http://127.0.0.1:80"),
            ("müller.de/über", "https://müller.de/über"),
            // Not an address: left for the policy to answer.
            ("Special:Search", "Special:Search"),
            ("javascript:alert(1)", "javascript:alert(1)"),
            ("file:///etc/passwd", "file:///etc/passwd"),
            ("data:text/html,x", "data:text/html,x"),
            ("user@b.test", "user@b.test"),
            ("festo", "festo"),
            ("festo umsatz.", "festo umsatz."),
        ] {
            assert_eq!(absolute(typed, || page.to_owned()), meant, "{typed}");
        }
        for current in ["", "about:blank", "file:///etc/x"] {
            assert_eq!(
                absolute("/passwd", || current.to_owned()),
                "/passwd",
                "{current}"
            );
        }
    }
}
