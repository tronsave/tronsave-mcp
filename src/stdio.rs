//! Local transport: the same tools as the hosted server for one client, over stdin and stdout.
//!
//! The process is one MCP session, so a fixed session id carries `tronsave_login`, and
//! `TRONSAVE_API_KEY` stands in for the `Authorization` header. Messages are handled strictly in
//! order: a call sent right after `tronsave_login` must see the login. Clients of the stateless
//! versions pass the login along themselves, see [`crate::modern`].
use crate::app::App;
use crate::auth::AuthHeaders;
use crate::mcp::{INTERNAL_ERROR, Message, classify, error_body, respond};
use crate::modern::{self, Accepted};
use crate::tools::Ctx;
use crate::{crypto, log};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Runs until stdin closes or `stop` resolves. A call that is running then is finished first.
pub async fn serve(app: Arc<App>, stop: impl Future<Output = ()>) -> std::io::Result<()> {
    let network = app.config.stdio_network;
    let headers = AuthHeaders {
        session_id: Some(crypto::uuid_v4()),
        authorization: app.config.stdio_api_key.as_ref().map(|key| format!("ApiKey {key}")),
        ..AuthHeaders::default()
    };
    log::info(
        "TronSave MCP stdio server started",
        || json!({ "network": network.as_str(), "version": app.config.server_version }),
    );
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut line = Vec::new();
    // Last messages of the open `subscriptions/listen` requests, by request id.
    let mut subscriptions: Vec<(Value, String)> = vec![];
    let mut stop = std::pin::pin!(stop);
    loop {
        line.clear();
        let read = tokio::select! {
            () = &mut stop => 0,
            read = input.read_until(b'\n', &mut line) => read?,
        };
        if read == 0 {
            for (_, closed) in subscriptions {
                output.write_all(format!("{closed}\n").as_bytes()).await?;
            }
            return output.flush().await;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else { continue };
        if message["method"] == "notifications/cancelled" && classify(&message) == Some(Message::Other) {
            subscriptions.retain(|(id, _)| *id != message["params"]["requestId"]);
        }
        if modern::is_modern(&message, None) {
            if let Some(answer) = stateless(&app, &headers, message, &mut subscriptions).await {
                output.write_all(format!("{answer}\n").as_bytes()).await?;
                output.flush().await?;
            }
            continue;
        }
        // Notifications and responses need no answer.
        if classify(&message) != Some(Message::Request) {
            continue;
        }
        let mut answer = match app.detect(&headers, network).await {
            Ok(auth) => {
                let session_id = headers.session_id.clone();
                let ctx = Ctx { app: app.clone(), auth, network, session_id, challenge: None, trace_parent: None };
                respond(&ctx, message).await
            }
            Err(e) => {
                log::error("MCP stdio message failed", || json!({ "error": e.to_string() }));
                error_body(INTERNAL_ERROR, "Session store unavailable. Retry shortly.", &message["id"])
            }
        };
        answer.push('\n');
        output.write_all(answer.as_bytes()).await?;
        output.flush().await?;
    }
}

/// Answers a message of the versions without sessions; `None` when it needs no answer.
async fn stateless(
    app: &Arc<App>,
    headers: &AuthHeaders,
    mut message: Value,
    subscriptions: &mut Vec<(Value, String)>,
) -> Option<String> {
    let (id, network) = (modern::id_of(&message), app.config.stdio_network);
    match modern::accept(&message, None) {
        Err(failure) => Some(failure.body(&id)),
        Ok(Accepted::Notification) => None,
        Ok(Accepted::Listen) => Some(match modern::subscription(app, &message) {
            Ok((opened, closed)) => {
                subscriptions.push((id, closed));
                opened
            }
            Err(failure) => failure.body(&id),
        }),
        Ok(Accepted::Request) => Some(match modern::identify(app, headers.clone(), network, &mut message).await {
            Ok(identity) => modern::respond(app, identity, network, None, message).await.1,
            Err(e) => {
                log::error("MCP stdio message failed", || json!({ "error": e.to_string() }));
                error_body(INTERNAL_ERROR, "Session store unavailable. Retry shortly.", &id)
            }
        }),
    }
}
