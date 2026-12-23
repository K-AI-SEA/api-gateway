//! `EndPoints` name → base URL. A moved endpoint is only adopted once its new host resolves.

use std::collections::HashMap;
use std::time::Duration;

use crate::config::Node;

pub type Endpoints = HashMap<String, String>;

pub fn configured(root: &Node) -> Endpoints {
    let mut out = Endpoints::new();
    for (name, node) in root.get("EndPoints").map(Node::children).unwrap_or_default() {
        let Some(url) = &node.value else { continue };
        if url
            .parse::<hyper::Uri>()
            .is_ok_and(|u| u.scheme().is_some() && u.authority().is_some())
        {
            out.insert(name.to_string(), url.clone());
        } else {
            tracing::error!("Endpoint {name} has an invalid URL {url} and is ignored");
        }
    }
    out
}

async fn resolves(url: &str, timeout: Duration) -> bool {
    let Ok(uri) = url.parse::<hyper::Uri>() else { return false };
    let Some(host) = uri.host() else { return false };
    let host = host.trim_matches(['[', ']']).to_string();
    let port = uri.port_u16().unwrap_or(80);
    match tokio::time::timeout(timeout, tokio::net::lookup_host((host, port))).await {
        Ok(Ok(mut addresses)) => addresses.next().is_some(),
        _ => false,
    }
}

pub async fn refresh(current: &Endpoints, next: Endpoints, timeout: Duration) -> Endpoints {
    if next.is_empty() && !current.is_empty() {
        tracing::warn!("EndPoints is empty; keeping the previous {} endpoints", current.len());
        return current.clone();
    }
    let mut out = Endpoints::new();
    for (name, url) in next {
        match current.get(&name) {
            Some(live) if *live != url && !resolves(&url, timeout).await => {
                tracing::warn!("Endpoint {name} is configured as {url}, which does not resolve yet; keeping {live}");
                out.insert(name, live.clone());
            }
            _ => {
                out.insert(name, url);
            }
        }
    }
    out
}
