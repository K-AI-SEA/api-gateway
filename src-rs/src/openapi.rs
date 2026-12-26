//! The downstream OpenAPI documents merged under the public paths.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::routes::Route;

/// The last failure of each endpoint's document.
#[derive(Default)]
pub struct Failures(HashMap<String, String>);

impl Failures {
    /// Records the outcome of a fetch, `None` for a success. True when it is not what the last fetch gave.
    pub fn changed(&mut self, name: &str, error: Option<&String>) -> bool {
        let last = match error {
            Some(error) => self.0.insert(name.to_string(), error.clone()),
            None => self.0.remove(name),
        };
        last.as_ref() != error
    }
}

pub fn merge(downstream: impl IntoIterator<Item = Value>, routes: &[Route]) -> Value {
    let mut paths = Map::new();
    let mut schemas = Map::new();
    for mut doc in downstream {
        let version = doc["openapi"].as_str().or(doc["swagger"].as_str()).is_some();
        if !version || !doc["components"].is_object() || !doc["paths"].is_object() {
            continue;
        }
        if let Some(found) = doc["components"]["schemas"].as_object() {
            for (name, schema) in found {
                schemas.entry(name.clone()).or_insert_with(|| schema.clone());
            }
        }
        let Value::Object(found) = doc["paths"].take() else { continue };
        for (path, mut item) in found {
            let bare = path.replace('/', "");
            let by_proxy = routes.iter().find(|r| r.proxy_url.replace('/', "") == bare);
            let Some(route) = by_proxy.or_else(|| routes.iter().find(|r| r.api_url.replace('/', "") == bare)) else {
                continue;
            };
            relax_arrays(&mut item);
            let tag = tag_for(&route.api_url);
            for (_, operation) in item.as_object_mut().into_iter().flatten() {
                if operation.get("tags").is_some() {
                    operation["tags"] = json!([tag]);
                }
            }
            let public = match by_proxy {
                Some(r) if !r.proxy_url.is_empty() && !r.api_url.is_empty() => path.replace(&r.proxy_url, &r.api_url),
                _ => path,
            };
            paths.insert(public, item);
        }
    }
    let mut out = json!({
        "openapi": "3.1.2",
        "info": { "title": "ApiGateway | v1", "version": "1.0.0" },
        "paths": paths,
    });
    if !schemas.is_empty() {
        out["components"] = json!({ "schemas": schemas });
    }
    out
}

fn tag_for(api_url: &str) -> String {
    let segments: Vec<&str> = api_url.split('/').filter(|s| !s.is_empty()).collect();
    let raw = segments.get(1).or(segments.first()).copied().unwrap_or("API");
    raw.replace('-', " ")
        .split(' ')
        .map(|word| {
            // An all-capitals word is left alone, as .NET's title casing does.
            if word.chars().any(char::is_lowercase) && !word.is_empty() || word.chars().all(|c| !c.is_uppercase()) {
                let mut chars = word.chars();
                chars.next().map_or(String::new(), |f| {
                    f.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                })
            } else {
                word.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A list of strings is never compulsory and is sent comma separated.
fn relax_arrays(item: &mut Value) {
    for (_, operation) in item.as_object_mut().into_iter().flatten() {
        let Some(parameters) = operation.get_mut("parameters").and_then(Value::as_array_mut) else {
            continue;
        };
        for parameter in parameters {
            if parameter["schema"]["type"] != "array" || parameter["schema"]["items"]["type"] != "string" {
                continue;
            }
            let mut relaxed = Map::new();
            for key in ["name", "in", "description"] {
                if let Some(value) = parameter.get(key) {
                    relaxed.insert(key.into(), value.clone());
                }
            }
            relaxed.insert("schema".into(), json!({ "type": "array", "items": parameter["schema"]["items"] }));
            // `style: form` is the default for a query parameter and is left unwritten.
            relaxed.insert("explode".into(), json!(false));
            *parameter = Value::Object(relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_new_only_when_it_differs_from_the_last() {
        let (missing, down) = ("status 404".to_string(), "unreachable".to_string());
        let mut failures = Failures::default();
        assert!(!failures.changed("a", None));
        assert!(failures.changed("a", Some(&missing)));
        assert!(!failures.changed("a", Some(&missing)));
        assert!(failures.changed("b", Some(&missing)));
        assert!(failures.changed("a", Some(&down)));
        assert!(failures.changed("a", None));
        assert!(!failures.changed("a", None));
    }
}
