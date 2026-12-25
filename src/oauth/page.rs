//! The sign-in page.
use crate::config::Network;
use crate::js;
use serde_json::json;

pub struct SignIn<'a> {
    pub request_id: &'a str,
    pub client_name: &'a str,
    /// Host that vouches for the client, if one does.
    pub publisher: Option<&'a str>,
    pub redirect_host: &'a str,
    pub network: Network,
    /// Message to sign, and its timestamp.
    pub sign: &'a (String, i64),
    pub nonce: &'a str,
    pub error: Option<&'a str>,
}

pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

pub fn render(input: &SignIn) -> String {
    let label = match input.network {
        Network::Testnet => "Nile testnet",
        Network::Mainnet => "TRON mainnet",
    };
    let error = input
        .error
        .map_or_else(String::new, |e| format!("<div class=\"error\" role=\"alert\">{}</div>", escape_html(e)));
    let sign = js::stringify(&json!({ "message": input.sign.0, "timestamp": input.sign.1 })).replace('<', "\\u003c");
    let client = escape_html(input.client_name);
    // The name is only a claim. This is what was verified, so it has a place that no name can reach.
    let publisher = input.publisher.map_or_else(String::new, |p| {
        format!("\n  <p>This app is published by <strong>{}</strong>.</p>", escape_html(p))
    });
    let host = escape_html(input.redirect_host);
    let request_id = escape_html(input.request_id);
    // One pass, so placeholders inside inserted values stay literal text.
    let mut parts = include_str!("../../resources/signin.html").split("{{");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let (name, rest) = part.split_once("}}").unwrap_or(("", part));
        out.push_str(match name {
            "CLIENT" => &client,
            "NETWORK_LABEL" => label,
            "HOST" => &host,
            "PUBLISHER" => &publisher,
            "ERROR_BLOCK" => &error,
            "REQUEST_ID" => &request_id,
            "NONCE" => input.nonce,
            "SIGN_JSON" => &sign,
            other => unreachable!("unknown placeholder {other}"),
        });
        out.push_str(rest);
    }
    out
}

/// The page handles credentials: never cache it, never frame it, only run its own script. There is
/// no `form-action`, because browsers apply it to the redirect back to the client.
pub fn headers(nonce: &str) -> [(&'static str, String); 4] {
    [
        ("cache-control", "no-store".into()),
        ("x-frame-options", "DENY".into()),
        ("referrer-policy", "no-referrer".into()),
        (
            "content-security-policy",
            format!(
                "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'"
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_controlled_text_is_escaped() {
        let page = render(&SignIn {
            request_id: "\"><script>",
            client_name: "<b>{{NONCE}}</b>",
            publisher: Some("p.example"),
            redirect_host: "x'y",
            network: Network::Testnet,
            sign: &("</script>".into(), 1),
            nonce: "N0",
            error: Some("a & b"),
        });
        assert!(page.contains("&lt;b&gt;{{NONCE}}&lt;/b&gt;") && page.contains("Nile testnet"));
        assert!(page.contains("published by <strong>p.example</strong>"));
        assert!(page.contains("a &amp; b") && page.contains("x&#39;y") && page.contains("nonce=\"N0\""));
        assert!(page.contains("\\u003c/script>") && !page.contains("\"><script>"));
    }
}
