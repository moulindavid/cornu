use std::io::Read as _;

use clap::Args;
use cornu_core::{Body, KeyValue, Request};

#[derive(Args)]
pub struct Overrides {
    /// Send this body instead of the saved one: text, @FILE, or @- for standard input.
    /// `{{variables}}` are resolved.
    #[arg(long, value_name = "BODY")]
    body: Option<String>,
    /// Set a header, replacing any saved one of that name; `Name:` alone removes it. Repeatable.
    #[arg(short = 'H', long = "header", value_name = "NAME: VALUE", value_parser = parse_header)]
    headers: Vec<(String, String)>,
}

fn parse_header(text: &str) -> Result<(String, String), String> {
    match text.split_once(':') {
        Some((name, value)) if !name.trim().is_empty() => {
            Ok((name.trim().to_owned(), value.trim().to_owned()))
        }
        _ => Err(format!("expected NAME: VALUE, got {text:?}")),
    }
}

impl Overrides {
    pub fn apply(&self, request: &mut Request) -> Result<(), String> {
        for (name, value) in &self.headers {
            request
                .headers
                .retain(|header| !header.key.eq_ignore_ascii_case(name));
            if !value.is_empty() {
                request.headers.push(KeyValue::new(name, value));
            }
        }
        if let Some(body) = &self.body {
            request.body = with_text(&request.body, read(body)?);
        }
        Ok(())
    }
}

fn read(body: &str) -> Result<String, String> {
    match body.strip_prefix('@') {
        Some("-") => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| format!("could not read the body from standard input: {error}"))?;
            Ok(text)
        }
        Some(path) => std::fs::read_to_string(path)
            .map_err(|error| format!("could not read the body from {path}: {error}")),
        None => Ok(body.to_owned()),
    }
}

/// A raw body keeps its content type; anything else becomes JSON when the text looks like it.
fn with_text(saved: &Body, text: String) -> Body {
    match saved {
        Body::Raw { content_type, .. } => Body::Raw {
            text,
            content_type: content_type.clone(),
        },
        Body::Json { .. } => Body::Json { text },
        _ if text.trim_start().starts_with(['{', '[']) => Body::Json { text },
        _ => Body::Raw {
            text,
            content_type: "text/plain".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use cornu_core::Method;

    use super::*;

    fn overrides(body: Option<&str>, headers: &[&str]) -> Overrides {
        Overrides {
            body: body.map(str::to_owned),
            headers: headers
                .iter()
                .map(|text| parse_header(text).unwrap())
                .collect(),
        }
    }

    #[test]
    fn headers_replace_saved_ones_and_an_empty_value_removes() {
        let mut request = Request::new(Method::Get, "http://x")
            .with_header("Accept", "text/html")
            .with_header("X-Trace", "1");
        overrides(
            None,
            &["accept: application/json", "X-Trace:", "X-New: a:b"],
        )
        .apply(&mut request)
        .unwrap();
        let headers: Vec<_> = request
            .headers
            .iter()
            .map(|header| (header.key.as_str(), header.value.as_str()))
            .collect();
        assert_eq!(headers, [("accept", "application/json"), ("X-New", "a:b")]);
        assert!(parse_header("no colon").is_err());
        assert!(parse_header(": value").is_err());
    }

    #[test]
    fn the_body_keeps_a_raw_content_type_or_becomes_json() {
        let raw = Body::Raw {
            text: "a".into(),
            content_type: "application/xml".into(),
        };
        assert_eq!(
            with_text(&raw, "<b/>".into()),
            Body::Raw {
                text: "<b/>".into(),
                content_type: "application/xml".into()
            }
        );
        assert_eq!(
            with_text(&Body::None, r#" {"id": {{id}}}"#.into()),
            Body::Json {
                text: r#" {"id": {{id}}}"#.into()
            }
        );
        assert_eq!(
            with_text(&Body::None, "hello".into()),
            Body::Raw {
                text: "hello".into(),
                content_type: "text/plain".into()
            }
        );
    }

    #[test]
    fn the_body_can_come_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.json");
        std::fs::write(&path, "[1]").unwrap();
        let mut request = Request::new(Method::Post, "http://x");
        overrides(Some(&format!("@{}", path.display())), &[])
            .apply(&mut request)
            .unwrap();
        assert_eq!(request.body, Body::Json { text: "[1]".into() });
        let missing = overrides(Some("@/nope/body.json"), &[]).apply(&mut request);
        assert!(missing.unwrap_err().contains("/nope/body.json"));
    }
}
