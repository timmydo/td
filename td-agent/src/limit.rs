//! How much a model's reply may run to (DESIGN.md §5, "Output limits").
//!
//! `max_tokens` counts reasoning and visible text together, and an effort
//! is a share of it on the models with a reasoning budget, so a limit is
//! sized from the text a request needs and the effort it is sent with.

use crate::client::Completion;
use crate::models::Model;

/// The most any request asks for on its own: what a log line holds.
pub const CEILING: u64 = crate::client::MAX_REPLY / 8;
/// The least a provider gives a model to reason with, which `max_tokens`
/// must exceed.
const REASONING: u64 = 1024;
/// The effort of a request that needs little thought, then what takes its
/// place on a model that does not list it, nearest first.
const LIGHT: &[&str] = &["low", "minimal", "medium", "high", "xhigh"];

/// What one kind of request needs of its reply, in tokens.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    /// The text and tool calls it should have room for after reasoning.
    pub visible: u64,
    /// The limit it is never asked below, but for the model, the context
    /// and the person's spending limits.
    pub least: u64,
}

/// A turn's step, a sub-agent's, and the last request of either.
pub const TURN: Room = Room {
    visible: 8192,
    least: crate::client::MAX_TOKENS,
};
pub const WRAP: Room = Room {
    visible: 4096,
    least: crate::conversation::WRAP_TOKENS,
};
/// A desktop round: 16,384 at low effort.
pub const DESKTOP: Room = Room {
    visible: 13_107,
    least: 4096,
};
pub const TITLE: Room = Room {
    visible: 256,
    least: 256,
};
/// Sent no effort, so sized for the model's own.
pub const CLASSIFIER: Room = Room {
    visible: 2048,
    least: 4096,
};
pub const REVIEW: Room = Room {
    visible: 6553,
    least: crate::review::DEFAULT_MAX_TOKENS,
};

/// A request's `max_tokens`: the most it asks for, and what it falls back
/// to where a spending limit or the context has no room for that.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limit {
    pub most: u64,
    pub least: u64,
}

/// The percentage of `max_tokens` an effort leaves for the reply's text.
fn left(model: Option<&Model>, effort: Option<&str>) -> u64 {
    match effort {
        Some("none") => 100,
        Some("minimal") => 90,
        Some("low") => 80,
        Some("medium") => 50,
        Some("high") => 20,
        Some(_) => 5,
        // The model's own default, not known here.
        None if model.is_some_and(|m| m.supports("reasoning")) => 50,
        None => 100,
    }
}

impl Room {
    /// The limit for a request to `model` at `effort`, within the model's
    /// largest completion.
    pub fn limit(self, model: Option<&Model>, effort: Option<&str>) -> Limit {
        let left = left(model, effort);
        let mut most = self.visible.saturating_mul(100).div_ceil(left);
        if left < 100 {
            most = most.max(self.visible.saturating_add(REASONING));
        }
        self.within(model, most)
    }

    /// The limit once a reply ran out: as much as any request asks for.
    pub fn again(self, model: Option<&Model>) -> Limit {
        self.within(model, CEILING)
    }

    fn within(self, model: Option<&Model>, most: u64) -> Limit {
        let cap = model
            .and_then(|m| m.max_completion_tokens)
            .unwrap_or(u64::MAX);
        Limit {
            most: most.min(CEILING).max(self.least).min(cap).max(1),
            least: self.least.min(cap).max(1),
        }
    }
}

/// A summary's `max_tokens`: `bound`, or what a model that reasons needs
/// where that is small. Sized as at low whatever nearest effort is sent,
/// since the steps kept beside a summary have what it leaves.
pub fn summary(bound: u64, model: Option<&Model>) -> u64 {
    let room = Room {
        visible: bound.saturating_mul(4) / 5,
        least: bound,
    };
    let reasons = model.is_some_and(|m| m.supports("reasoning"));
    room.limit(model, reasons.then_some("low")).most
}

/// The effort a request that needs little thought is sent with: low, or
/// the nearest the model lists; none for a model that takes none.
pub fn light(model: Option<&Model>) -> Option<&'static str> {
    let model = model.filter(|m| m.supports("reasoning"))?;
    LIGHT
        .iter()
        .copied()
        .find(|effort| model.efforts.is_empty() || model.efforts.iter().any(|e| e == effort))
}

/// Whether a reply spent its limit with nothing to show for it.
pub fn ran_out(reply: &Completion) -> bool {
    reply.finish == "length"
        && reply.calls.is_empty()
        && reply.content.as_deref().is_none_or(|c| c.trim().is_empty())
}

/// Whether a call in a reply that reached its limit may lack part of its
/// `arguments`: empty ones too, which otherwise read as `{}`.
pub fn cut_call(arguments: &str) -> bool {
    arguments.trim().is_empty() || td_json::parse(arguments).is_err()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::models::Models;

    fn model(parameters: &str, most: &str) -> Model {
        Models::from_provider(
            format!(
                r#"{{"data":[{{"id":"m","supported_parameters":[{parameters}],"top_provider":{{"max_completion_tokens":{most}}},"reasoning":{{"supported_efforts":["high","medium"]}}}}]}}"#
            )
            .as_bytes(),
        )
        .unwrap()
        .models
        .remove(0)
    }

    #[test]
    fn a_limit_leaves_the_text_its_room_beside_the_reasoning() {
        let thinks = model(r#""reasoning""#, "null");
        for (effort, most) in [
            ("none", 16_384),
            ("low", 16_384),
            ("medium", 16_384),
            ("high", 40_960),
            ("xhigh", 65_536),
        ] {
            let limit = TURN.limit(Some(&thinks), Some(effort));
            assert_eq!((limit.most, limit.least), (most, 16_384), "{effort}");
        }
        assert_eq!(DESKTOP.limit(Some(&thinks), Some("low")).most, 16_384);
        assert_eq!(
            REVIEW.limit(Some(&thinks), Some("high")).most,
            crate::review::DEFAULT_MAX_TOKENS
        );
        assert_eq!(CLASSIFIER.limit(Some(&thinks), None).most, 4096);
        // More than the least a provider reasons with, however short the
        // text.
        assert_eq!(TITLE.limit(Some(&thinks), Some("low")).most, 1280);
        assert_eq!(TITLE.limit(None, None).most, 256);
        assert_eq!(TURN.again(Some(&thinks)).most, CEILING);
        // A summary's bound is its whole reply's, whatever effort is the
        // nearest light one, but for a small one's room to reason.
        for (bound, most) in [(800, 1664), (6_000, 6_000), (20_000, 20_000)] {
            assert_eq!(summary(bound, Some(&thinks)), most);
            assert_eq!(summary(bound, None), bound);
        }
        assert_eq!(summary(CEILING, Some(&thinks)), CEILING);
        // Nor does one whose list names no effort td-agent sends.
        let mut other = thinks.clone();
        other.efforts = vec!["none".into()];
        assert_eq!(light(Some(&other)), None);
        assert_eq!(summary(20_000, Some(&other)), 20_000);
        // Never past the model's largest completion.
        let small = model(r#""reasoning""#, "1000");
        for limit in [
            TURN.limit(Some(&small), Some("high")),
            TURN.again(Some(&small)),
        ] {
            assert_eq!((limit.most, limit.least), (1000, 1000));
        }
    }

    #[test]
    fn a_light_effort_is_one_the_model_takes() {
        assert_eq!(light(None), None);
        assert_eq!(light(Some(&model("", "null"))), None);
        let mut thinks = model(r#""reasoning""#, "null");
        assert_eq!(light(Some(&thinks)), Some("medium"));
        thinks.efforts.clear();
        assert_eq!(light(Some(&thinks)), Some("low"));
    }

    #[test]
    fn a_cut_call_is_one_that_may_lack_arguments() {
        assert!(cut_call("") && cut_call(r#"{"path": "a"#) && !cut_call("{}"));
    }
}
