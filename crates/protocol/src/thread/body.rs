//! What the sealed body of an entry says, as JSON.
//!
//! Everything in it is a claim by its author, the clock included, and
//! untrusted text for every reader, also after it verifies.

use std::{collections::HashSet, fmt};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, MapAccess, SeqAccess, Visitor},
};

/// The body of `created`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedBody {
    pub label: String,
    /// The owner's name.
    pub name: String,
}

/// The body of `member_added`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberAddedBody {
    pub name: String,
}

/// The body of a content entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    Prompt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<u64>,
        text: String,
        #[serde(default)]
        source: Source,
    },
    /// The agent's final answer.
    Reply {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<u64>,
        text: String,
    },
    Tool(ToolCall),
    /// A message to teammates outside a turn.
    Note {
        /// The author's clock, in Unix seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<u64>,
        text: String,
    },
    TurnEnded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<u64>,
        reason: EndReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        #[serde(default)]
        dirty: bool,
    },
    /// Entries this machine could not record.
    Gap {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<u64>,
        missing: u64,
    },
    /// A later duet's, shown as "needs a newer duet".
    #[serde(other)]
    Unknown,
}

/// A finished tool call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    pub name: String,
    /// The input as JSON text.
    pub input: String,
    pub output: String,
    pub status: ToolStatus,
    /// Whether the harness gave less than the whole output.
    #[serde(default)]
    pub cut: bool,
    #[serde(default)]
    pub subagent: bool,
}

/// Who a prompt came from, as far as the harness says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Person,
    Automatic,
    /// Nothing says, so duet never calls it the person's words.
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Failed,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Finished,
    Interrupted,
    TakenOver,
    Stopped,
    #[serde(other)]
    Unknown,
}

/// Whether `text` is one JSON object, and nothing in it names a field twice.
/// Two readers could pick two different values for such a field, so a body
/// like that is unreadable to all of them, whatever its kind.
#[must_use]
pub fn is_object(text: &str) -> bool {
    text.trim_start().starts_with('{') && serde_json::from_str::<Distinct>(text).is_ok()
}

/// Any JSON value in which every name of an object is there once.
struct Distinct;

impl<'de> Deserialize<'de> for Distinct {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for Distinct {
    type Value = Self;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON without a repeated name")
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self, A::Error> {
        while items.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Self, A::Error> {
        let mut names = HashSet::new();
        while let Some(name) = fields.next_key::<String>()? {
            if !names.insert(name) {
                return Err(A::Error::custom("a repeated name"));
            }
            fields.next_value::<Self>()?;
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_from_a_newer_duet_is_kept_as_unknown() -> serde_json::Result<()> {
        let newer: Content = serde_json::from_str(r#"{"kind":"video","frames":[1]}"#)?;
        assert_eq!(newer, Content::Unknown);
        let padded: Content = serde_json::from_str("{\"kind\":\"note\",\"text\":\"hi\"}   ")?;
        assert_eq!(
            padded,
            Content::Note {
                at: None,
                text: "hi".into()
            }
        );
        let ended = r#"{"kind":"turn_ended","reason":"evicted","mood":"good"}"#;
        assert!(matches!(
            serde_json::from_str(ended)?,
            Content::TurnEnded {
                reason: EndReason::Unknown,
                ..
            }
        ));
        Ok(())
    }
}
