//! Private stdin/stdout policy adapter for the local Mac watcher. Never logs content.
use serde_json::{json, Value};
use shogun_core::capture::{
    dedup::{decide_text_revision, TextRevision},
    exclusion::{is_known_browser, is_terminal, ExclusionPolicy},
    is_own_app,
    noise::clean_line,
    secret_field::is_secret_field,
};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};

#[derive(Default)]
struct Policy {
    previous: HashMap<String, String>,
}

impl Policy {
    fn handle(&mut self, input: &Value) -> Option<Value> {
        let bundle = input["bundle"].as_str()?;
        if bundle.is_empty()
            || is_own_app(bundle, "")
            || is_terminal(bundle)
            || ExclusionPolicy::new()
                .is_excluded(bundle, input["title"].as_str())
                .is_some()
        {
            return None;
        }
        match input["op"].as_str()? {
            "allow" => {
                if is_known_browser(bundle)
                    && input.get("title").is_some()
                    && input["title"].as_str()?.trim().is_empty()
                {
                    return None;
                }
                Some(json!(true))
            }
            "field" => {
                let hints = input["hints"].as_array()?.iter().filter_map(Value::as_str);
                (!is_secret_field(input["role"].as_str()?, input["subrole"].as_str(), hints))
                    .then_some(json!(true))
            }
            "snapshot" => {
                let mut seen = std::collections::HashSet::new();
                let text = input["text"]
                    .as_str()?
                    .lines()
                    .filter_map(clean_line)
                    .map(|line| shogun_redact::redact(&line).into_owned())
                    .filter(|line| seen.insert(line.clone()))
                    .collect::<Vec<_>>()
                    .join("\n");
                if text.is_empty() || text.len() > 16384 {
                    return None;
                }
                let old = self.previous.insert(bundle.to_owned(), text.clone());
                let revision = old.as_ref().map(|prev| decide_text_revision(prev, &text));
                match revision {
                    Some(TextRevision::Unchanged | TextRevision::StateOnly) => None,
                    Some(TextRevision::Delta(delta)) => {
                        Some(json!({"kind":"addition","text":delta}))
                    }
                    _ => Some(json!({"kind":"snapshot","text":text})),
                }
            }
            "forget" => {
                self.previous.remove(bundle);
                Some(json!(true))
            }
            _ => None,
        }
    }
}

fn main() -> io::Result<()> {
    let mut policy = Policy::default();
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let response = serde_json::from_str(&line?)
            .ok()
            .and_then(|v| policy.handle(&v));
        writeln!(out, "{}", response.unwrap_or(Value::Null))?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gate_and_revision() {
        let mut p = Policy::default();
        for bundle in [
            "com.apple.Passwords",
            "com.apple.Terminal",
            "com.syogun.shogunai",
        ] {
            assert!(p.handle(&json!({"bundle":bundle,"op":"allow"})).is_none());
        }
        assert!(p
            .handle(&json!({"bundle":"demo","op":"field","role":"AXTextArea","hints":["password"]}))
            .is_none());
        let frame = json!({"bundle":"demo","op":"snapshot","text":"Release June 18"});
        assert!(p.handle(&frame).is_some());
        assert!(p.handle(&frame).is_none());
        assert!(p
            .handle(&json!({"bundle":"demo","op":"snapshot","text":"Release June 24"}))
            .is_some());
    }
}
