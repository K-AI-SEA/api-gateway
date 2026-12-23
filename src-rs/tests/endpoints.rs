//! What a configuration change does to the endpoint directory.

use std::time::Duration;

use api_gateway::endpoints::{Endpoints, refresh};

fn map(pairs: &[(&str, &str)]) -> Endpoints {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

async fn refreshed(current: &[(&str, &str)], next: &[(&str, &str)]) -> Endpoints {
    refresh(&map(current), map(next), Duration::from_secs(2)).await
}

#[tokio::test]
async fn new_names_go_live_and_removed_ones_go() {
    let out = refreshed(&[("a", "http://a/")], &[("b", "http://no-such-host.invalid/")]).await;
    assert_eq!(out, map(&[("b", "http://no-such-host.invalid/")]));
}

#[tokio::test]
async fn a_move_is_adopted_only_once_the_new_host_resolves() {
    let out = refreshed(&[("a", "http://old/")], &[("a", "http://no-such-host.invalid/")]).await;
    assert_eq!(out, map(&[("a", "http://old/")]));
    let out = refreshed(&[("a", "http://old/")], &[("a", "http://localhost:1/")]).await;
    assert_eq!(out, map(&[("a", "http://localhost:1/")]));
}

#[tokio::test]
async fn an_emptied_section_keeps_what_there_was() {
    assert_eq!(refreshed(&[("a", "http://a/")], &[]).await, map(&[("a", "http://a/")]));
}
