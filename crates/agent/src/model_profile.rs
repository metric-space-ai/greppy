//! What greppy finds out about a model on its own.
//!
//! A run needs two numbers: how much one response may contain and how much the
//! context holds. Nobody has to look them up. They come, in this order, from
//! what the provider answered to an earlier request, from its model list, and
//! from safe defaults. A provider that refuses a number names the right one;
//! that number is used at once and kept for the next run.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Response limit for a model nobody says anything about. A longer answer
/// continues in the next request, so a low value costs a turn, not the task.
pub const DEFAULT_OUTPUT_TOKENS: u64 = 32_000;
/// Tried when a provider refuses the response limit without naming its own.
const CAUTIOUS_OUTPUT_TOKENS: u64 = 8_192;
/// Smaller numbers in an error text are codes or counts, not limits.
const SMALLEST_LIMIT: u64 = 256;

/// Limits of one model behind one endpoint, in tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelProfile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

impl ModelProfile {
    /// `self` where it knows a value, `other` where it does not.
    pub fn or(self, other: Self) -> Self {
        Self {
            max_output_tokens: self.max_output_tokens.or(other.max_output_tokens),
            context_window: self.context_window.or(other.context_window),
        }
    }

    /// Response limit to send. An unknown one leaves room for the prompt.
    pub fn output_tokens(&self) -> u64 {
        self.max_output_tokens.unwrap_or_else(|| {
            self.context_window
                .map_or(DEFAULT_OUTPUT_TOKENS, |window| {
                    DEFAULT_OUTPUT_TOKENS.min(window / 4)
                })
                .max(1)
        })
    }

    /// Prompt size at which history has to be checkpointed to stay inside the
    /// window: 80 % of it, less when the response needs more than the rest.
    pub fn prompt_budget(&self) -> Option<u64> {
        let window = self.context_window?;
        Some(
            (window / 5 * 4)
                .min(window.saturating_sub(self.output_tokens()))
                .max(window / 4),
        )
    }
}

/// Limits learned from providers, kept in one JSON file per user.
#[derive(Debug, Default)]
pub struct ModelProfiles {
    path: Option<PathBuf>,
    learned: BTreeMap<String, ModelProfile>,
}

impl ModelProfiles {
    /// An unreadable file only means that everything is learned again.
    pub fn open(path: PathBuf) -> Self {
        let learned = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path: Some(path),
            learned,
        }
    }

    pub fn get(&self, endpoint: &str, model: &str) -> ModelProfile {
        self.learned
            .get(&key(endpoint, model))
            .copied()
            .unwrap_or_default()
    }

    /// Keep what `news` says; what it does not mention stays.
    pub fn learn(&mut self, endpoint: &str, model: &str, news: ModelProfile) -> io::Result<()> {
        let key = key(endpoint, model);
        let merged = news.or(self.learned.get(&key).copied().unwrap_or_default());
        self.learned.insert(key.clone(), merged);
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        // Another run may have learned about another model in the meantime.
        let mut all = Self::open(path.clone()).learned;
        all.insert(key, merged);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&temp, serde_json::to_vec_pretty(&all)?)?;
        std::fs::rename(temp, path)
    }
}

fn key(endpoint: &str, model: &str) -> String {
    format!("{model} @ {endpoint}")
}

/// Limits a `/v1/models` entry states. Field names differ between providers.
pub(crate) fn from_catalog_entry(entry: &Value) -> ModelProfile {
    let first = |paths: &[&str]| {
        paths
            .iter()
            .filter_map(|path| entry.pointer(path).and_then(Value::as_u64))
            .find(|n| *n > 0 && *n != u64::MAX)
    };
    ModelProfile {
        max_output_tokens: first(&[
            "/max_completion_tokens",
            "/max_output_tokens",
            "/output_token_limit",
            "/max_tokens",
            "/limits/max_output_tokens",
            "/top_provider/max_completion_tokens",
        ]),
        context_window: first(&[
            "/context_window",
            "/context_length",
            "/max_context_length",
            "/max_input_tokens",
            "/max_model_len",
            "/input_token_limit",
            "/limits/max_context_window_tokens",
        ]),
    }
}

/// What a refused request says about the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// `max_tokens` is too high. `stated` is false when the provider did not
    /// name its limit and the value is only a cautious next try.
    OutputLimit { profile: ModelProfile, stated: bool },
    /// The prompt does not fit the window.
    ContextOverflow { window: Option<u64> },
}

/// Read a 4xx answer to a request that asked for `sent` output tokens.
pub(crate) fn refusal(status: u16, body: &str, sent: u64) -> Option<Refusal> {
    if !matches!(status, 400 | 413 | 422) {
        return None;
    }
    let text = body.to_ascii_lowercase();
    let window = [
        "maximum context length is",
        "maximum context length of",
        "context window of",
        "context window is",
        "context length is",
        "context length of",
    ]
    .iter()
    .find_map(|phrase| number_after(&text, phrase));
    let names_output = [
        "max_tokens",
        "max_completion_tokens",
        "max_output_tokens",
        "maximum allowed number of output tokens",
    ]
    .iter()
    .any(|name| text.contains(name));
    if names_output && !text.contains("prompt is too long") {
        if let Some(window) = window {
            // The response limit and the prompt share the window.
            let output = window / 4;
            if output > 0 && output < sent {
                return Some(Refusal::OutputLimit {
                    profile: ModelProfile {
                        max_output_tokens: Some(output),
                        context_window: Some(window),
                    },
                    stated: true,
                });
            }
        } else if let Some(limit) = numbers(&text)
            .into_iter()
            .filter(|n| (SMALLEST_LIMIT..sent).contains(n))
            .max()
        {
            return Some(Refusal::OutputLimit {
                profile: ModelProfile {
                    max_output_tokens: Some(limit),
                    context_window: None,
                },
                stated: true,
            });
        } else if sent > CAUTIOUS_OUTPUT_TOKENS {
            return Some(Refusal::OutputLimit {
                profile: ModelProfile {
                    max_output_tokens: Some(CAUTIOUS_OUTPUT_TOKENS),
                    context_window: None,
                },
                stated: false,
            });
        }
    }
    let overflow = window.is_some()
        || [
            "prompt is too long",
            "context_length_exceeded",
            "exceeds the context window",
            "exceed the context window",
            "context window exceeds",
            "input is too long",
            "too many input tokens",
        ]
        .iter()
        .any(|phrase| text.contains(phrase));
    overflow.then(|| Refusal::ContextOverflow {
        // Anthropic: "prompt is too long: 215000 tokens > 200000 maximum".
        window: window.or_else(|| {
            text.contains("prompt is too long")
                .then(|| number_after(&text, ">"))
                .flatten()
        }),
    })
}

fn number_after(text: &str, phrase: &str) -> Option<u64> {
    let rest = &text[text.find(phrase)? + phrase.len()..];
    let digits: String = rest
        .trim_start_matches([' ', ':'])
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse().ok().filter(|n| *n >= SMALLEST_LIMIT)
}

/// Free-standing numbers. Digits inside an identifier (request ids, model
/// names) and a lone `(2013)` error code are not numbers here.
fn numbers(text: &str) -> Vec<u64> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        let before = start.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(at).copied();
        let part_of_word =
            |b: Option<u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let code = before == Some(b'(') && after == Some(b')');
        if !part_of_word(before) && !part_of_word(after) && !code {
            found.extend(text[start..at].parse::<u64>().ok());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(limit: u64) -> Option<Refusal> {
        Some(Refusal::OutputLimit {
            profile: ModelProfile {
                max_output_tokens: Some(limit),
                context_window: None,
            },
            stated: true,
        })
    }

    #[test]
    fn a_refused_response_limit_names_the_right_one() {
        for body in [
            "max_tokens: 32000 > 8192, which is the maximum allowed number of output tokens for m-1022",
            "Invalid max_tokens value, the valid range of max_tokens is [1, 8192]",
            "max_tokens is too large: 32000. This model supports at most 8192 completion tokens (2013)",
            r#"{"error":{"message":"max_tokens must be <= 8192"},"request_id":"0779967a78"}"#,
        ] {
            assert_eq!(refusal(400, body, 32_000), output(8192), "{body}");
        }
        // Without a number: a cautious try that is not kept.
        assert_eq!(
            refusal(
                400,
                "invalid params, max_tokens out of range (2013)",
                32_000
            ),
            Some(Refusal::OutputLimit {
                profile: ModelProfile {
                    max_output_tokens: Some(8192),
                    context_window: None
                },
                stated: false
            })
        );
        assert_eq!(refusal(400, "max_tokens out of range", 8192), None);
    }

    #[test]
    fn a_refusal_names_the_window() {
        let shared = "'max_tokens' is too large: 32000. This model's maximum context length is 32768 tokens and your request has 1200 input tokens";
        assert_eq!(
            refusal(400, shared, 32_000),
            Some(Refusal::OutputLimit {
                profile: ModelProfile {
                    max_output_tokens: Some(8192),
                    context_window: Some(32768)
                },
                stated: true
            })
        );
        for (body, window) in [
            (
                "prompt is too long: 215000 tokens > 200000 maximum",
                Some(200_000),
            ),
            (
                "This model's maximum context length is 128000 tokens. However, your messages resulted in 130000 tokens.",
                Some(128_000),
            ),
            ("invalid params, context window exceeds limit (2013)", None),
        ] {
            assert_eq!(
                refusal(400, body, 8192),
                Some(Refusal::ContextOverflow { window }),
                "{body}"
            );
        }
    }

    #[test]
    fn other_errors_teach_nothing() {
        assert_eq!(refusal(400, "unknown model 'm-4096'", 32_000), None);
        assert_eq!(refusal(401, "max_tokens 8192", 32_000), None);
        assert_eq!(refusal(429, "maximum context length is 8192", 32_000), None);
    }

    #[test]
    fn limits_follow_from_what_is_known() {
        let nothing = ModelProfile::default();
        assert_eq!(nothing.output_tokens(), 32_000);
        assert_eq!(nothing.prompt_budget(), None);
        let small = ModelProfile {
            context_window: Some(32_768),
            ..nothing
        };
        assert_eq!(small.output_tokens(), 8192);
        assert_eq!(small.prompt_budget(), Some(24_576));
        let long_answers = ModelProfile {
            max_output_tokens: Some(128_000),
            context_window: Some(200_000),
        };
        assert_eq!(long_answers.prompt_budget(), Some(72_000));
    }

    #[test]
    fn learned_limits_survive_the_run_per_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("greppy/model-profiles.json");
        let mut first = ModelProfiles::open(path.clone());
        let mut second = ModelProfiles::open(path.clone());
        let limit = ModelProfile {
            max_output_tokens: Some(8192),
            context_window: None,
        };
        let window = ModelProfile {
            max_output_tokens: None,
            context_window: Some(200_000),
        };
        first.learn("http://a", "m", limit).unwrap();
        second.learn("http://b", "m", limit).unwrap();
        first.learn("http://a", "m", window).unwrap();
        let next = ModelProfiles::open(path);
        assert_eq!(next.get("http://a", "m"), limit.or(window));
        assert_eq!(next.get("http://b", "m"), limit);
        assert_eq!(next.get("http://c", "m"), ModelProfile::default());
    }
}
